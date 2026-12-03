use std::path::{Path, PathBuf};

use cap_std::fs::Dir;
use clap::{value_parser, Args};
use walkdir::WalkDir;

use crate::api::{is_missing_asset, plugin_archive_name, plugin_asset_url, WasmEdgeApiClient};
use crate::system::plugins::{linux_plugin_platform_key, plugin_platform_key};
use crate::system::OsSpec;
use crate::target::{LinuxBuild, TargetArch, TargetOS};
use crate::{
    cli::{CommandContext, CommandExecutor},
    commands::{
        resolve_normalized_install_path,
        runtime::{
            open_install_root, open_versions_root, recorded_linux_build,
            select_usable_managed_runtime,
        },
    },
    error::{Error, Result},
    fs as wfs, system,
};

use super::utils::find_plugin_shared_objects;
use super::version::PluginVersion;

#[derive(Debug, Args)]
pub struct PluginInstallArgs {
    /// Space-separated names and versions of plugins to install, e.g. `plugin1 plugin2@version`
    #[arg(value_parser = value_parser!(PluginVersion))]
    pub plugins: Vec<PluginVersion>,

    /// Optional temporary directory for staging downloads
    #[arg(short, long)]
    pub tmpdir: Option<PathBuf>,

    /// Install plugins into this runtime version (defaults to latest installed)
    #[arg(long, value_name = "RUNTIME_VERSION")]
    pub runtime: Option<String>,

    /// Set the install location for the WasmEdge runtime (defaults to $HOME/.wasmedge)
    #[arg(short, long)]
    pub path: Option<PathBuf>,

    /// Skip checksum retrieval and verification for the downloaded plugin archive.
    ///
    /// This option disables integrity verification against the release-level
    /// SHA256SUM file.
    #[arg(long)]
    pub no_verify: bool,
}

impl PluginInstallArgs {
    /// Parent directory under which the per-run randomized staging root is
    /// created.
    ///
    /// Deliberately *not* a predictable subdirectory such as the former
    /// `<temp>/wasmedgeup/plugins`: `create_dir_all` would follow a symlink a
    /// local attacker pre-plants at that guessable path, redirecting a
    /// privileged download/extract outside the temp root (CWE-59). Returning
    /// the bare (trusted, OS-managed) temp dir — or the user's `--tmpdir` —
    /// means the only directory created here is the randomized, exclusively
    /// created root from `create_temp_workspace`, which an attacker cannot
    /// pre-create.
    fn staging_parent(&self) -> PathBuf {
        self.tmpdir.clone().unwrap_or_else(std::env::temp_dir)
    }
}

impl CommandExecutor for PluginInstallArgs {
    /// Executes the plugin installation process by resolving the target runtime version,
    /// detecting the platform key, downloading the plugin asset, unpacking it, discovering
    /// the plugin shared objects, and copying them into the versioned plugin directory.
    ///
    /// # Steps
    /// 1. Resolve the target runtime version (either a specific version or the latest installed one).
    /// 2. Detect the host system specs and compute the plugin platform key (version-aware for Linux manylinux baseline and Darwin major on macOS).
    /// 3. For each requested plugin, construct the release asset URL and download it to a temporary workspace.
    /// 4. Unpack the archive into the workspace.
    /// 5. Discover plugin artifacts and copy them into `versions/<version>/plugin`.
    /// 6. If no plugin shared objects are found, emit a warning and include a listing of archive contents to aid debugging.
    ///
    /// # Arguments
    /// * `ctx` - The command context containing the HTTP client and progress/settings.
    ///
    /// # Errors
    /// Returns an error if any step fails, such as permissions issues on the version directory,
    /// unsupported platform determination, download failures, extraction errors, or invalid inputs
    #[tracing::instrument(name = "plugin.install", skip_all, fields(plugins = ?self.plugins))]
    async fn execute(self, ctx: CommandContext) -> Result<()> {
        if self.plugins.is_empty() {
            return Err(Error::NoPluginsSpecified);
        }

        let target_dir = resolve_normalized_install_path(self.path.clone())?;
        let Some(install_root) = open_install_root(&target_dir)? else {
            return Err(Error::VersionNotFound {
                version: self
                    .runtime
                    .clone()
                    .unwrap_or_else(|| "<none installed>".to_string()),
            });
        };
        let Some(versions_root) = open_versions_root(&install_root, &target_dir)? else {
            return Err(Error::VersionNotFound {
                version: self
                    .runtime
                    .clone()
                    .unwrap_or_else(|| "<none installed>".to_string()),
            });
        };
        let (runtime_version, version_root) =
            select_runtime_version(&versions_root, self.runtime.as_deref())?;
        let version_dir = target_dir
            .join("versions")
            .join(runtime_version.to_string());

        if !wfs::can_write_to_cap_directory(&version_root) {
            return Err(crate::commands::insufficient_permissions(
                &version_dir,
                "write to target version directory",
                &runtime_version.to_string(),
            ));
        }

        let specs = system::detect();
        let build = plugin_build(&version_root, &specs.os)?;
        let dest_plugin = version_dir.join("plugin");
        let dest_plugin_root =
            wfs::open_or_create_cap_dir_nofollow(&version_root, Path::new("plugin")).map_err(
                |source| Error::Io {
                    action: "open plugin directory".to_string(),
                    path: dest_plugin.display().to_string(),
                    source,
                },
            )?;

        // Windows ships zip archives; other platforms ship tar.gz. The local
        // boolean is named for the *archive format* (what the call sites
        // actually need) rather than the host OS.
        let is_zip = matches!(specs.os.os_type, crate::target::TargetOS::Windows);

        // One exclusive, randomized root per run holds every plugin's staging
        // directory. It is created directly under the trusted temp dir (not a
        // predictable path), so a local attacker cannot pre-plant a symlink to
        // redirect staging. It is removed when `plugins_root` is dropped at the
        // end of this method or on any early return.
        let staging_parent = self.staging_parent();
        let plugins_root = wfs::create_temp_workspace(&staging_parent, "wasmedgeup-plugins")?;
        for plugin in &self.plugins {
            // Keep the plugin's own version typed: when the user passes
            // `plugin@version`, the version may differ from `runtime_version`
            // and `plugin_platform_key` is version-aware (manylinux2014 vs
            // manylinux_2_28 boundary at 0.15). Computing os_key against the
            // runtime once would build wrong URLs for `plugin@<older>`
            // installs.
            let (name, pver_semver) = match plugin {
                PluginVersion::Name(n) => (n.as_str(), runtime_version.clone()),
                PluginVersion::NameAndVersion(n, v) => (n.as_str(), v.clone()),
            };
            let pver = pver_semver.to_string();
            let os_key = match build {
                Some(build) => linux_plugin_platform_key(&specs.os, build, &pver_semver)?,
                None => plugin_platform_key(&specs.os, &pver_semver)?,
            };
            tracing::debug!(%name, %pver, platform_key = %os_key, "Resolved plugin asset platform key");

            let url = plugin_asset_url(name, &pver, &os_key, is_zip)?;
            tracing::debug!(%name, %pver, %url, "Downloading plugin");

            let workspace =
                wfs::create_temp_workspace(plugins_root.path(), &format!("{name}-{pver}"))?;
            let workspace_dir = workspace.path();
            let archive_path = if is_zip {
                workspace_dir.join("plugin.zip")
            } else {
                workspace_dir.join("plugin.tar.gz")
            };

            if let Err(error) = ctx
                .client
                .download_to_path(url, &archive_path, ctx.no_progress, "plugin download")
                .await
            {
                if !is_missing_asset(&error) {
                    return Err(error);
                }
                let mut hint = switch_build_hint(
                    &runtime_version,
                    build,
                    &specs.os,
                    self.path.as_ref().map(|_| target_dir.as_path()),
                );
                if !hint.is_empty()
                    && !ubuntu_build_publishes(&ctx.client, name, &pver_semver, &specs.os).await?
                {
                    hint.clear();
                }
                return Err(Error::PluginNotPublished {
                    plugin: name.to_string(),
                    version: pver,
                    platform: os_key,
                    hint,
                });
            }

            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .open(&archive_path)
                .map_err(|source| Error::Io {
                    action: "open archive".to_string(),
                    path: archive_path.display().to_string(),
                    source,
                })?;

            if self.no_verify {
                tracing::warn!(plugin = %name, "Skipping plugin checksum verification due to --no-verify flag");
            } else {
                let archive_name = plugin_archive_name(name, &pver, &os_key, is_zip);
                let expected = ctx
                    .client
                    .get_archive_checksum(&pver, &archive_name)
                    .await
                    .inspect_err(
                        |e| tracing::error!(error = %e, "Failed to get plugin checksum"),
                    )?;
                tracing::debug!(plugin = %name, checksum = %expected, "Got plugin checksum");
                WasmEdgeApiClient::verify_file_checksum(&mut file, &expected).await?;
                tracing::debug!(plugin = %name, "Plugin checksum verified");
            }

            wfs::extract_archive(file, workspace_dir).await?;

            let paths = find_plugin_shared_objects(workspace_dir);
            let copied = copy_plugin_shared_objects(&paths, &dest_plugin_root, &dest_plugin).await;

            if copied == 0 {
                // Nothing landed in `dest_plugin` — either the archive held no
                // usable shared object or every copy failed. List the archive
                // contents to aid diagnosis, then fail instead of reporting a
                // bogus success. `workspace` (a `TempDir`) is dropped on return,
                // cleaning up the staging directory.
                let mut entries: Vec<String> = Vec::new();
                for e in WalkDir::new(workspace_dir)
                    .into_iter()
                    .filter_map(|e| e.ok())
                {
                    let p = e.path();
                    if p.is_file() {
                        let rel = p.strip_prefix(workspace_dir).unwrap_or(p);
                        entries.push(rel.display().to_string());
                    }
                }
                tracing::error!(
                    plugin = %name,
                    root = %workspace_dir.display(),
                    entries = ?entries,
                    "No plugin shared object was installed; archive contents listed for diagnosis"
                );
                return Err(Error::PluginNotInstalled {
                    plugin: name.to_string(),
                    version: pver.clone(),
                });
            }

            // The shared objects are already copied into `dest_plugin`, so a
            // cleanup failure must not abort the remaining plugins. Mirror
            // install.rs and surface it via `close()` rather than letting
            // `TempDir`'s Drop swallow the error silently.
            let workspace_path = workspace_dir.to_path_buf();
            if let Err(e) = workspace.close() {
                tracing::warn!(error = %e, plugin = %name, path = %workspace_path.display(), "Failed to clean up plugin workspace; continuing");
            }

            tracing::info!(plugin = %name, version = %pver, "Installed plugin successfully");
        }

        Ok(())
    }
}

pub(super) fn select_runtime_version(
    versions_root: &Dir,
    requested: Option<&str>,
) -> Result<(semver::Version, Dir)> {
    select_usable_managed_runtime(versions_root, requested, "<none installed>")
}

/// The Linux build to download plugins from, which must match the runtime's.
/// Runtimes installed before the build was recorded came from the manylinux build.
fn plugin_build(version_root: &Dir, os: &OsSpec) -> Result<Option<LinuxBuild>> {
    if !matches!(os.os_type, TargetOS::Linux | TargetOS::Ubuntu) {
        return Ok(None);
    }
    Ok(Some(
        recorded_linux_build(version_root)?.unwrap_or(LinuxBuild::Manylinux),
    ))
}

/// Whether the Ubuntu build publishes `plugin` at `version` for the Linux `os`.
async fn ubuntu_build_publishes(
    client: &WasmEdgeApiClient,
    plugin: &str,
    version: &semver::Version,
    os: &OsSpec,
) -> Result<bool> {
    let platform = linux_plugin_platform_key(os, LinuxBuild::Ubuntu, version)?;
    let url = plugin_asset_url(plugin, &version.to_string(), &platform, false)?;
    Ok(client.head_ok(url).await)
}

/// How to get plugins only published for the Ubuntu build when the runtime is
/// from the manylinux build, or empty when that does not apply. Only on x86_64
/// does the Ubuntu build publish more plugins than manylinux. `install_path`
/// is the install root the user chose with `--path`.
fn switch_build_hint(
    runtime: &semver::Version,
    build: Option<LinuxBuild>,
    os: &OsSpec,
    install_path: Option<&Path>,
) -> String {
    if build != Some(LinuxBuild::Manylinux)
        || !matches!(
            (os.os_type, os.arch),
            (TargetOS::Ubuntu, TargetArch::X86_64)
        )
    {
        return String::new();
    }
    let path = install_path
        .map(|path| {
            format!(
                " --path '{}'",
                path.display().to_string().replace('\'', r"'\''")
            )
        })
        .unwrap_or_default();
    format!(
        "\nWasmEdge {runtime} was installed from the manylinux build; some plugins are only \
         published for the Ubuntu build. To switch, run `wasmedgeup remove {runtime}{path}` and \
         `wasmedgeup install {runtime}{path}`, then install your plugins again."
    )
}

/// Copy each discovered plugin shared object in `paths` into `dest_plugin`,
/// returning how many were copied successfully. Per-object failures are logged
/// and counted as failures (not aborts) so one unreadable file does not lose
/// the rest; the caller treats a zero return as "nothing was installed" rather
/// than reporting a false success.
async fn copy_plugin_shared_objects(
    paths: &[PathBuf],
    dest_plugin_root: &Dir,
    dest_plugin: &Path,
) -> usize {
    let mut copied = 0usize;
    for src in paths {
        let file_name = src.file_name().unwrap_or_default();
        let dest = dest_plugin.join(file_name);
        match wfs::copy_file_to_cap_dir(src, dest_plugin_root, file_name, &dest).await {
            Ok(()) => {
                copied += 1;
                tracing::debug!(from = %src.display(), to = %dest.display(), "Copied plugin shared object");
            }
            Err(e) => {
                tracing::warn!(error = %e, from = %src.display(), to = %dest.display(), "Failed to copy plugin shared object");
            }
        }
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;

    #[test]
    fn staging_parent_has_no_predictable_subdir() {
        // The staging parent must be the bare temp dir, with no attacker-
        // guessable subdirectory (e.g. `wasmedgeup/plugins`) that could be
        // pre-symlinked; the randomized root created inside it via
        // `create_temp_workspace` provides containment instead.
        let default = PluginInstallArgs {
            plugins: vec![],
            tmpdir: None,
            runtime: None,
            path: None,
            no_verify: false,
        };
        assert_eq!(default.staging_parent(), std::env::temp_dir());

        // An explicit --tmpdir is honored verbatim (no subdir appended).
        let custom = PathBuf::from("/custom/tmp");
        let overridden = PluginInstallArgs {
            plugins: vec![],
            tmpdir: Some(custom.clone()),
            runtime: None,
            path: None,
            no_verify: false,
        };
        assert_eq!(overridden.staging_parent(), custom);
    }

    #[tokio::test]
    async fn copy_plugin_objects_counts_only_successful_copies() {
        let src_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let a = src_dir.path().join("liba.so");
        let b = src_dir.path().join("libb.so");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let dest_root = Dir::open_ambient_dir(dest.path(), ambient_authority()).unwrap();

        let copied = copy_plugin_shared_objects(&[a, b], &dest_root, dest.path()).await;

        assert_eq!(copied, 2);
        assert!(dest.path().join("liba.so").exists());
        assert!(dest.path().join("libb.so").exists());
    }

    #[tokio::test]
    async fn copy_plugin_objects_returns_zero_when_every_copy_fails() {
        let dest = tempfile::tempdir().unwrap();
        // Discovery found a candidate, but its source does not exist so the
        // copy fails. Pre-fix this still reported "Installed successfully"
        // because the count came from candidates, not successful copies.
        let missing = dest.path().join("missing-src").join("libplugin.so");
        let dest_root = Dir::open_ambient_dir(dest.path(), ambient_authority()).unwrap();

        let copied =
            copy_plugin_shared_objects(std::slice::from_ref(&missing), &dest_root, dest.path())
                .await;

        assert_eq!(copied, 0);
    }

    #[tokio::test]
    async fn copy_plugin_objects_counts_partial_success() {
        let src_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let good = src_dir.path().join("libgood.so");
        std::fs::write(&good, b"ok").unwrap();
        let missing = src_dir.path().join("libmissing.so"); // never created
        let dest_root = Dir::open_ambient_dir(dest.path(), ambient_authority()).unwrap();

        let copied = copy_plugin_shared_objects(&[good, missing], &dest_root, dest.path()).await;

        assert_eq!(copied, 1);
    }

    fn os_spec(os_type: TargetOS) -> OsSpec {
        OsSpec {
            os_type,
            arch: crate::target::TargetArch::X86_64,
            distro: None,
            version: None,
            kernel: None,
            libc: crate::system::LibcSpec {
                kind: crate::system::LibcKind::Glibc,
                version: None,
            },
        }
    }

    #[test]
    fn plugins_follow_the_recorded_runtime_build() {
        let root = tempfile::tempdir().unwrap();
        let version_root = Dir::open_ambient_dir(root.path(), ambient_authority()).unwrap();
        assert_eq!(
            plugin_build(&version_root, &os_spec(TargetOS::Ubuntu)).unwrap(),
            Some(LinuxBuild::Manylinux)
        );

        crate::commands::runtime::record_linux_build(&version_root, LinuxBuild::Ubuntu).unwrap();
        assert_eq!(
            plugin_build(&version_root, &os_spec(TargetOS::Linux)).unwrap(),
            Some(LinuxBuild::Ubuntu)
        );
        assert_eq!(
            plugin_build(&version_root, &os_spec(TargetOS::Darwin)).unwrap(),
            None
        );
    }

    #[test]
    fn only_manylinux_runtimes_on_ubuntu_x86_64_suggest_switching_builds() {
        let runtime = semver::Version::parse("0.17.2").unwrap();
        let ubuntu = os_spec(TargetOS::Ubuntu);
        let hint = switch_build_hint(&runtime, Some(LinuxBuild::Manylinux), &ubuntu, None);
        assert!(hint.contains("`wasmedgeup remove 0.17.2`"), "{hint}");
        assert!(hint.contains("`wasmedgeup install 0.17.2`"), "{hint}");

        let mut ubuntu_aarch64 = os_spec(TargetOS::Ubuntu);
        ubuntu_aarch64.arch = crate::target::TargetArch::Aarch64;
        let no_hint = [
            (Some(LinuxBuild::Ubuntu), ubuntu),
            (Some(LinuxBuild::Manylinux), os_spec(TargetOS::Linux)),
            (Some(LinuxBuild::Manylinux), ubuntu_aarch64),
            (None, os_spec(TargetOS::Darwin)),
        ];
        for (build, os) in no_hint {
            assert_eq!(
                switch_build_hint(&runtime, build, &os, None),
                "",
                "{build:?} {os:?}"
            );
        }
    }

    #[test]
    fn switch_build_hint_keeps_the_custom_install_path() {
        let runtime = semver::Version::parse("0.17.2").unwrap();
        let hint = switch_build_hint(
            &runtime,
            Some(LinuxBuild::Manylinux),
            &os_spec(TargetOS::Ubuntu),
            Some(Path::new("/opt/it's wasmedge")),
        );
        let path = r"--path '/opt/it'\''s wasmedge'";
        assert!(
            hint.contains(&format!("`wasmedgeup remove 0.17.2 {path}`")),
            "{hint}"
        );
        assert!(
            hint.contains(&format!("`wasmedgeup install 0.17.2 {path}`")),
            "{hint}"
        );
    }
}
