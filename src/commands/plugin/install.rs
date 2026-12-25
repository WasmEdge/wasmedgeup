use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use cap_std::fs::Dir;
use clap::{value_parser, Args};
use walkdir::WalkDir;

use crate::api::{
    is_missing_asset, plugin_archive_name, plugin_archive_url, plugin_asset_url, WasmEdgeApiClient,
};
use crate::system::plugins::{require_darwin_kernel_major, resolve_plugin_archive};
use crate::system::OsSpec;
use crate::target::{linux::LinuxPlatform, TargetArch, TargetOS};
use crate::{
    cli::{CommandContext, CommandExecutor},
    commands::{
        path_argument, resolve_normalized_install_path,
        runtime::{open_install_root, open_versions_root, select_usable_managed_runtime},
    },
    error::{Error, Result},
    fs as wfs, system,
};

use super::utils::find_plugin_shared_objects;
use super::version::PluginVersion;

#[derive(Debug, Args)]
pub struct PluginInstallArgs {
    /// Plugin names. An explicit `name@version` must match the runtime release.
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
    /// 2. Resolve the installed platform and validate all requested versions.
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

        let names = matching_plugins(&self.plugins, &runtime_version)?;
        let (os, _, _) = system::os::detect_os();
        #[cfg(target_os = "linux")]
        let lock = crate::commands::runtime::lock_directory(&version_root)?;
        let os_key = super::installed_platform(&version_root, &runtime_version, &os)?;
        let pver = runtime_version.to_string();
        let checksums = if self.no_verify {
            tracing::warn!("Skipping plugin checksum verification due to --no-verify flag");
            None
        } else {
            Some(ctx.client.release_checksums(&pver).await?)
        };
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
        let is_zip = matches!(os.os_type, crate::target::TargetOS::Windows);

        // One exclusive, randomized root per run holds every plugin's staging
        // directory. It is created directly under the trusted temp dir (not a
        // predictable path), so a local attacker cannot pre-plant a symlink to
        // redirect staging. It is removed when `plugins_root` is dropped at the
        // end of this method or on any early return.
        let staging_parent = self.staging_parent();
        let plugins_root = Arc::new(wfs::create_temp_workspace(
            &staging_parent,
            "wasmedgeup-plugins",
        )?);
        let (darwin_files, darwin_major) = if os.os_type == TargetOS::Darwin {
            let major = require_darwin_kernel_major(&os)?;
            let files = ctx.client.github_release_files(&pver).await?;
            (Some(files), Some(major))
        } else {
            (None, None)
        };
        for name in names {
            tracing::debug!(%name, %pver, platform_key = %os_key, "Resolved plugin asset platform key");

            let (archive_name, url) = if let Some(files) = &darwin_files {
                let archive_name =
                    resolve_plugin_archive(files, name, &pver, &os_key, darwin_major)?;
                let url = plugin_archive_url(&pver, &archive_name)?;
                (archive_name, url)
            } else {
                let archive_name = plugin_archive_name(name, &pver, &os_key, is_zip);
                let url = plugin_asset_url(name, &pver, &os_key, is_zip)?;
                (archive_name, url)
            };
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
                    &os_key,
                    &os,
                    self.path.as_ref().map(|_| target_dir.as_path()),
                );
                if !hint.is_empty()
                    && !ubuntu_build_publishes(&ctx.client, name, &runtime_version, &os).await?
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

            if let Some(checksums) = &checksums {
                let expected = checksums.get(&archive_name)?;
                WasmEdgeApiClient::verify_file_checksum(&mut file, &expected).await?;
            }

            wfs::extract_archive(file, workspace_dir).await?;

            // A blocking copy outlives a cancelled caller. Keep its source,
            // pinned destination and version lock alive until the last write.
            let parent = Arc::clone(&plugins_root);
            let destination = dest_plugin_root.try_clone()?;
            let display = dest_plugin.clone();
            #[cfg(target_os = "linux")]
            let worker_lock = lock.try_clone()?;
            let (copied, workspace) = tokio::task::spawn_blocking(move || {
                #[cfg(target_os = "linux")]
                let _guard = worker_lock;
                let _parent = parent;
                let paths = find_plugin_shared_objects(workspace.path());
                (
                    copy_plugin_shared_objects(&paths, &destination, &display),
                    workspace,
                )
            })
            .await
            .map_err(crate::error::join_err_to_io_error)?;
            let workspace_dir = workspace.path();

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

fn matching_plugins<'a>(
    plugins: &'a [PluginVersion],
    runtime: &semver::Version,
) -> Result<Vec<&'a str>> {
    plugins
        .iter()
        .map(|plugin| match plugin {
            PluginVersion::NameAndVersion(name, version) if version != runtime => {
                Err(Error::PluginVersionMismatch {
                    plugin: name.clone(),
                    version: version.to_string(),
                    runtime: runtime.to_string(),
                })
            }
            PluginVersion::Name(name) | PluginVersion::NameAndVersion(name, _) => Ok(name.as_str()),
        })
        .collect()
}

/// Whether the Ubuntu build publishes `plugin` at `version` for the Linux `os`.
async fn ubuntu_build_publishes(
    client: &WasmEdgeApiClient,
    plugin: &str,
    version: &semver::Version,
    os: &OsSpec,
) -> Result<bool> {
    let Ok(platform) = client
        .runtime_asset(version, Some(TargetOS::Ubuntu), os.arch)
        .await
    else {
        return Ok(false);
    };
    let Some(key) = platform.linux_platform else {
        return Ok(false);
    };
    let url = plugin_asset_url(plugin, &version.to_string(), key.key(), false)?;
    Ok(client.head_ok(url).await)
}

/// How to get plugins only published for the Ubuntu build when the runtime is
/// from the manylinux build, or empty when that does not apply. Only on x86_64
/// does the Ubuntu build publish more plugins than manylinux. `install_path`
/// is the install root the user chose with `--path`.
fn switch_build_hint(
    runtime: &semver::Version,
    key: &str,
    os: &OsSpec,
    install_path: Option<&Path>,
) -> String {
    if !LinuxPlatform::parse(key).is_some_and(|p| p.os() == TargetOS::Linux && p.arch() == os.arch)
        || !matches!(
            (os.os_type, os.arch),
            (TargetOS::Ubuntu, TargetArch::X86_64)
        )
    {
        return String::new();
    }
    let path = path_argument(install_path);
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
fn copy_plugin_shared_objects(
    paths: &[PathBuf],
    dest_plugin_root: &Dir,
    dest_plugin: &Path,
) -> usize {
    let mut copied = 0usize;
    for src in paths {
        let file_name = src.file_name().unwrap_or_default();
        let dest = dest_plugin.join(file_name);
        match wfs::copy_file_to_cap_dir(src, dest_plugin_root, file_name, &dest) {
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

    #[test]
    fn copy_plugin_objects_counts_only_successful_copies() {
        let src_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let a = src_dir.path().join("liba.so");
        let b = src_dir.path().join("libb.so");
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let dest_root = Dir::open_ambient_dir(dest.path(), ambient_authority()).unwrap();

        let copied = copy_plugin_shared_objects(&[a, b], &dest_root, dest.path());

        assert_eq!(copied, 2);
        assert!(dest.path().join("liba.so").exists());
        assert!(dest.path().join("libb.so").exists());
    }

    #[test]
    fn copy_plugin_objects_returns_zero_when_every_copy_fails() {
        let dest = tempfile::tempdir().unwrap();
        // Discovery found a candidate, but its source does not exist so the
        // copy fails. Pre-fix this still reported "Installed successfully"
        // because the count came from candidates, not successful copies.
        let missing = dest.path().join("missing-src").join("libplugin.so");
        let dest_root = Dir::open_ambient_dir(dest.path(), ambient_authority()).unwrap();

        let copied =
            copy_plugin_shared_objects(std::slice::from_ref(&missing), &dest_root, dest.path());

        assert_eq!(copied, 0);
    }

    #[test]
    fn copy_plugin_objects_counts_partial_success() {
        let src_dir = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let good = src_dir.path().join("libgood.so");
        std::fs::write(&good, b"ok").unwrap();
        let missing = src_dir.path().join("libmissing.so"); // never created
        let dest_root = Dir::open_ambient_dir(dest.path(), ambient_authority()).unwrap();

        let copied = copy_plugin_shared_objects(&[good, missing], &dest_root, dest.path());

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
    fn validate_the_whole_batch_before_installing() {
        let runtime = semver::Version::new(0, 17, 2);
        let mut batch = vec!["a".parse().unwrap(), "b@0.17.2".parse().unwrap()];
        assert_eq!(matching_plugins(&batch, &runtime).unwrap(), ["a", "b"]);
        batch.push("c@0.17.2-rc.1".parse().unwrap());
        assert!(matches!(
            matching_plugins(&batch, &runtime),
            Err(Error::PluginVersionMismatch { .. })
        ));
    }

    #[test]
    fn only_manylinux_runtimes_on_ubuntu_x86_64_suggest_switching_builds() {
        let runtime = semver::Version::parse("0.17.2").unwrap();
        let ubuntu = os_spec(TargetOS::Ubuntu);
        let hint = switch_build_hint(&runtime, "manylinux_2_28_x86_64", &ubuntu, None);
        assert!(hint.contains("`wasmedgeup remove 0.17.2`"), "{hint}");
        assert!(hint.contains("`wasmedgeup install 0.17.2`"), "{hint}");

        let mut ubuntu_aarch64 = os_spec(TargetOS::Ubuntu);
        ubuntu_aarch64.arch = crate::target::TargetArch::Aarch64;
        let no_hint = [
            ("ubuntu20.04_x86_64", ubuntu),
            ("manylinux_2_28_x86_64", os_spec(TargetOS::Linux)),
            ("manylinux_2_28_x86_64", ubuntu_aarch64),
            ("darwin_arm64", os_spec(TargetOS::Darwin)),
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
            "manylinux_2_28_x86_64",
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
