use crate::api::{plugin_assets, Checksums};
use crate::cli::{CommandContext, CommandExecutor};
use crate::commands::{
    resolve_normalized_install_path,
    runtime::{
        installed_version_root, latest_usable_managed_version, open_install_root,
        open_versions_root,
    },
};
use crate::prelude::*;
use crate::system;
use crate::system::plugins::{
    darwin_kernel_major, darwin_platform_key, platform_for_release, resolve_plugin_archive,
};
use crate::system::OsSpec;
use crate::target::TargetOS;
use clap::Args;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Args)]
pub struct PluginListArgs {
    /// Show all (including assets that are not found for this runtime/platform)
    #[arg(long)]
    all: bool,

    /// Override the WasmEdge runtime version to check (e.g., 0.15.0)
    #[arg(long)]
    runtime: Option<String>,

    /// Filter by a single plugin name
    #[arg(long)]
    name: Option<String>,

    /// Set the install location for the WasmEdge runtime (defaults to $HOME/.wasmedge)
    ///
    /// Without `--runtime`, plugins are listed for the latest runtime installed there.
    #[arg(short, long)]
    path: Option<PathBuf>,
}

impl PluginListArgs {
    /// Linux uses the same managed runtime as plugin install. An explicit
    /// tag can also preview a release before installing it.
    fn resolve_runtime_tag(runtime: Option<String>, path: Option<&Path>) -> Result<String> {
        if let Some(tag) = runtime {
            return Ok(tag);
        }
        if cfg!(target_os = "linux") || path.is_some() {
            return latest_installed_runtime(path);
        }
        system::toolchain::get_installed_wasmedge_version().ok_or(Error::RuntimeNotFound)
    }
}

impl CommandExecutor for PluginListArgs {
    async fn execute(self, ctx: CommandContext) -> Result<()> {
        let runtime = Self::resolve_runtime_tag(self.runtime, self.path.as_deref())?;
        let version =
            semver::Version::parse(&runtime).map_err(|source| Error::SemVer { source })?;
        let (os, _, _) = system::os::detect_os();
        let installed = installed_key(&version, &os, self.path)?;
        let files = ctx.client.github_release_files(&runtime).await?;
        let platform = match installed {
            Some(key) => key,
            None if os.os_type == TargetOS::Darwin => darwin_platform_key(os.arch),
            None => platform_for_release(&os, &version, &files)?,
        };

        let rows = plugin_rows_for_release(
            &files,
            &runtime,
            &platform,
            darwin_kernel_major(&os),
            self.name.as_deref(),
            self.all,
        )?;
        let checksums = if rows.iter().any(|row| row.archive.is_some()) {
            match ctx.client.release_checksums(&runtime).await {
                Ok(sums) => Some(sums),
                Err(Error::ChecksumNotFound { .. }) => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        print_plugin_table(&rows, &runtime, &platform, self.all, checksums.as_ref());
        Ok(())
    }
}

#[derive(Debug)]
struct Row {
    name: String,
    archive: Option<String>,
}

impl Row {
    fn status(&self, checksums: Option<&Checksums>) -> &'static str {
        let Some(archive) = &self.archive else {
            return "not found";
        };
        if checksums.is_some_and(|sums| sums.get(archive).is_ok()) {
            "available"
        } else {
            "unverified (requires --no-verify)"
        }
    }
}

/// List names from this release only. An archive on another platform can
/// contribute a missing row for --all, but never makes a plugin available.
fn plugin_rows_for_release(
    files: &[String],
    tag: &str,
    platform: &str,
    darwin_major: Option<u32>,
    filter: Option<&str>,
    all: bool,
) -> Result<Vec<Row>> {
    let names: BTreeSet<_> = plugin_assets(files, tag)
        .into_iter()
        .map(|asset| asset.plugin)
        .filter(|name| filter.is_none_or(|filter| filter == name))
        .collect();
    let mut rows = Vec::new();
    for name in names {
        match resolve_plugin_archive(files, &name, tag, platform, darwin_major) {
            Ok(archive) => rows.push(Row {
                name,
                archive: Some(archive),
            }),
            Err(Error::PluginNotPublished { .. }) => {
                if all {
                    rows.push(Row {
                        name,
                        archive: None,
                    });
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(rows)
}

fn installed_key(
    version: &semver::Version,
    os: &OsSpec,
    path: Option<PathBuf>,
) -> Result<Option<String>> {
    let root = installed_version_root(&resolve_normalized_install_path(path)?, version)?;
    root.map(|root| super::installed_platform(&root, version, os))
        .transpose()
}

/// The latest runtime wasmedgeup installed under `path`.
fn latest_installed_runtime(path: Option<&Path>) -> Result<String> {
    let install_path = resolve_normalized_install_path(path.map(Path::to_path_buf))?;
    let latest = match open_install_root(&install_path)? {
        Some(install_root) => match open_versions_root(&install_root, &install_path)? {
            Some(versions_root) => latest_usable_managed_version(&versions_root)?,
            None => None,
        },
        None => None,
    };
    latest
        .map(|version| version.to_string())
        .ok_or_else(|| Error::VersionNotFound {
            version: "<none installed>".to_string(),
        })
}

fn print_plugin_table(
    rows: &[Row],
    runtime: &str,
    platform: &str,
    show_missing_hint: bool,
    checksums: Option<&Checksums>,
) {
    const NAME_W: usize = 28;
    const VER_W: usize = 12;
    const STATUS_W: usize = 40;

    println!("Runtime: {runtime}\nPlatform: {platform}");
    if rows.is_empty() {
        println!(
            "\nNo plugins {} for this runtime/platform.",
            if show_missing_hint {
                "(including missing entries)"
            } else {
                "found"
            }
        );
        return;
    }

    println!("\n{:<NAME_W$} {:<VER_W$} STATUS", "PLUGIN", "VERSION",);
    println!(
        "{} {} {}",
        "-".repeat(NAME_W),
        "-".repeat(VER_W),
        "-".repeat(STATUS_W),
    );
    for r in rows {
        println!(
            "{:<NAME_W$} {:<VER_W$} {}",
            r.name,
            runtime,
            r.status(checksums)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::plugin_archive_name;
    use crate::commands::runtime::{record_platform, RecordedPlatform};
    use crate::system::{LibcKind, LibcSpec};
    use crate::target::linux::LinuxPlatform;
    use crate::target::{TargetArch, TargetOS};
    use cap_std::{ambient_authority, fs::Dir};

    fn plugin_rows(
        files: &[String],
        tag: &str,
        platform: &str,
        filter: Option<&str>,
        all: bool,
    ) -> Vec<Row> {
        plugin_rows_for_release(files, tag, platform, None, filter, all).unwrap()
    }

    fn ubuntu_x86_64() -> OsSpec {
        OsSpec {
            os_type: TargetOS::Ubuntu,
            arch: TargetArch::X86_64,
            distro: None,
            version: None,
            kernel: None,
            libc: LibcSpec {
                kind: LibcKind::Glibc,
                version: None,
            },
        }
    }

    #[test]
    fn preview_matches_plugins_to_the_available_runtime_for_an_unlisted_tag() {
        let tag = "9.0.0-rc.1";
        let files = [
            "WasmEdge-9.0.0-rc.1-manylinux_2_28_x86_64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasi_crypto-9.0.0-rc.1-manylinux_2_28_x86_64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasi_nn-ggml-9.0.0-rc.1-ubuntu20.04_x86_64.tar.gz".to_owned(),
        ];
        let platform = platform_for_release(&ubuntu_x86_64(), &tag.parse().unwrap(), &files)
            .expect("preview platform");
        assert_eq!(platform, "manylinux_2_28_x86_64");
        let rows = plugin_rows(&files, tag, &platform, None, false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "wasi_crypto");
        assert_eq!(rows[0].archive.as_ref(), Some(&files[1]));
    }

    #[test]
    fn plugin_status_requires_a_checksum_for_the_exact_platform_archive() {
        let tag = "0.15.0";
        let digest = "ab".repeat(32);
        let unverified = "unverified (requires --no-verify)";
        for (platform, extension, wrong_extension) in [
            ("darwin_arm64", "tar.gz", "zip"),
            ("windows_x86_64", "zip", "tar.gz"),
        ] {
            let base = format!("WasmEdge-plugin-wasi_nn-ggml-{tag}-{platform}");
            let files = [format!("{base}.{extension}")];
            let rows = plugin_rows(&files, tag, platform, None, false);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].status(None), unverified);

            let wrong = Checksums::new(tag, format!("{digest}  {base}.{wrong_extension}"));
            assert_eq!(rows[0].status(Some(&wrong)), unverified);
            let matching = Checksums::new(tag, format!("{digest}  {}", files[0]));
            assert_eq!(rows[0].status(Some(&matching)), "available");
        }
    }

    #[test]
    fn list_all_keeps_unavailable_plugins_separate() {
        let ubuntu = "ubuntu20.04_x86_64";
        let linux = "manylinux_2_28_x86_64";
        let tag = "0.18.1";
        let files = [
            plugin_archive_name("wasi_crypto", tag, ubuntu, false),
            plugin_archive_name("wasi_crypto", tag, linux, false),
            plugin_archive_name("wasi_nn-ggml-noavx", tag, ubuntu, false),
            plugin_archive_name("wasi_nn-ggml-noavx", tag, linux, true),
            plugin_archive_name("wrong-version", "0.17.2", linux, false),
        ];
        let rows = plugin_rows(&files, tag, linux, None, true);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "wasi_crypto");
        let sums = Checksums::new(tag, format!("{}  {}", "ab".repeat(32), files[1]));
        assert_eq!(rows[0].status(Some(&sums)), "available");
        assert_eq!(rows[1].name, "wasi_nn-ggml-noavx");
        assert_eq!(rows[1].status(Some(&sums)), "not found");
        assert_eq!(rows[1].status(None), "not found");
        assert_eq!(plugin_rows(&files, tag, linux, None, false).len(), 1);
        assert_eq!(
            plugin_rows(&files, tag, ubuntu, Some("wasi_nn-ggml-noavx"), false).len(),
            1
        );
    }

    #[test]
    fn platform_follows_the_installed_runtime_build() {
        let root = tempfile::tempdir().unwrap();
        let version_dir = root.path().join("versions").join("0.17.2");
        std::fs::create_dir_all(version_dir.join("bin")).unwrap();
        std::fs::write(version_dir.join("bin").join("wasmedge"), "runtime").unwrap();
        let ubuntu = ubuntu_x86_64();
        let key = |runtime: &str| {
            installed_key(
                &semver::Version::parse(runtime).unwrap(),
                &ubuntu,
                Some(root.path().to_path_buf()),
            )
        };
        assert!(matches!(key("0.17.2"), Err(Error::UnknownPlatform { .. })));
        let version_root = Dir::open_ambient_dir(&version_dir, ambient_authority()).unwrap();
        record_platform(
            &version_root,
            RecordedPlatform::Linux(LinuxPlatform::parse("manylinux_2_28_aarch64").unwrap()),
        )
        .unwrap();
        assert_eq!(
            key("0.17.2").unwrap().as_deref(),
            Some("manylinux_2_28_aarch64")
        );
        assert_eq!(key("0.18.1").unwrap(), None);
    }

    #[test]
    fn path_selects_the_latest_runtime_installed_there() {
        let root = tempfile::tempdir().unwrap();
        let tag = |runtime: Option<&str>| {
            PluginListArgs::resolve_runtime_tag(runtime.map(str::to_string), Some(root.path()))
        };
        assert!(matches!(tag(None), Err(Error::VersionNotFound { .. })));

        for version in ["0.17.2", "0.18.1"] {
            let bin = root.path().join("versions").join(version).join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("wasmedge"), "runtime").unwrap();
        }
        assert_eq!(tag(None).unwrap(), "0.18.1");
        assert_eq!(tag(Some("0.17.2")).unwrap(), "0.17.2");
    }

    #[cfg(unix)]
    #[test]
    fn platform_lookup_reports_an_unusable_install_root() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), root.path().join("versions")).unwrap();

        assert!(matches!(
            installed_key(
                &semver::Version::new(0, 17, 2),
                &ubuntu_x86_64(),
                Some(root.path().to_path_buf())
            ),
            Err(Error::InvalidPath { .. })
        ));
    }

    #[test]
    fn macos_plugin_lookup_resolves_per_plugin_by_darwin_kernel() {
        let tag = "0.18.1";
        let files = [
            "WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasmedge_image-0.18.1-darwin_24-arm64.tar.gz".to_owned(),
        ];
        let darwin_25_arm64 = OsSpec {
            os_type: TargetOS::Darwin,
            arch: TargetArch::Aarch64,
            distro: None,
            version: Some("25.1.0".to_owned()),
            kernel: None,
            libc: LibcSpec {
                kind: LibcKind::Unknown,
                version: None,
            },
        };
        let platform =
            platform_for_release(&darwin_25_arm64, &tag.parse().unwrap(), &files).unwrap();
        assert_eq!(platform, "darwin_arm64");
        let rows = plugin_rows_for_release(
            &files,
            tag,
            &platform,
            darwin_kernel_major(&darwin_25_arm64),
            None,
            false,
        )
        .unwrap();
        assert_eq!(rows.len(), 2, "expected both plugins, got {rows:?}");
        assert_eq!(rows[0].name, "wasi_nn-ggml");
        assert_eq!(rows[0].archive.as_deref(), Some(files[0].as_str()));
        assert_eq!(rows[1].name, "wasmedge_image");
        assert_eq!(rows[1].archive.as_deref(), Some(files[1].as_str()));

        let digest = "ab".repeat(32);
        let sums = Checksums::new(
            tag,
            format!("{digest}  {}\n{digest}  {}", files[0], files[1]),
        );
        assert_eq!(rows[0].status(Some(&sums)), "available");
        assert_eq!(rows[1].status(Some(&sums)), "available");
    }

    #[test]
    fn macos_plugin_list_uses_unversioned_without_kernel_and_errors_on_fallback_without_kernel() {
        let tag = "0.18.1";
        let unversioned_only =
            ["WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz".to_owned()];
        let rows =
            plugin_rows_for_release(&unversioned_only, tag, "darwin_arm64", None, None, false)
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].archive.as_deref(),
            Some(unversioned_only[0].as_str())
        );

        let fallback_needed = [
            "WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasmedge_image-0.18.1-darwin_24-arm64.tar.gz".to_owned(),
        ];
        let err = plugin_rows_for_release(&fallback_needed, tag, "darwin_arm64", None, None, false)
            .unwrap_err();
        assert!(
            matches!(err, Error::DarwinKernelVersion { .. }),
            "expected DarwinKernelVersion, got {err:?}"
        );

        let linux_only = [
            "WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasi_nn-openvino-0.18.1-ubuntu20.04_x86_64.tar.gz".to_owned(),
        ];
        let rows =
            plugin_rows_for_release(&linux_only, tag, "darwin_arm64", None, None, false).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "wasi_nn-ggml");
    }
}
