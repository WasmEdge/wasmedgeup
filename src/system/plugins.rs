use crate::api::plugin_archive_name;
use crate::error::{Error, Result};
use crate::system::spec::{LibcKind, OsSpec};
use crate::target::{linux::LinuxPlatform, TargetArch, TargetOS};
use semver::Version;

/// Lowest Darwin kernel major version probed during macOS plugin lookup.
pub const MIN_DARWIN_KERNEL_MAJOR: u32 = 22;

/// Convert architecture to Darwin-specific string (arm64 vs aarch64).
fn arch_to_darwin_string(arch: &TargetArch) -> &'static str {
    match arch {
        TargetArch::Aarch64 => "arm64",
        TargetArch::X86_64 => "x86_64",
    }
}

/// Return the unversioned Darwin plugin platform key (`darwin_<arch>`).
pub fn darwin_platform_key(arch: TargetArch) -> String {
    format!("darwin_{}", arch_to_darwin_string(&arch))
}

/// Check if `archive` is a versioned Darwin archive (`darwin_<digits>-<arch>`) for `plugin` and `runtime`.
fn is_versioned_darwin_archive(archive: &str, plugin: &str, runtime: &str, arch: &str) -> bool {
    let prefix = format!("WasmEdge-plugin-{plugin}-{runtime}-darwin_");
    let suffix = format!("-{arch}.tar.gz");
    archive
        .strip_prefix(&prefix)
        .and_then(|rest| rest.strip_suffix(&suffix))
        .is_some_and(|ver| !ver.is_empty() && ver.chars().all(|c| c.is_ascii_digit()))
}

/// Extract the Darwin kernel major version (e.g. `"25.1.0"` -> `Some(25)`).
pub fn darwin_kernel_major(os: &OsSpec) -> Option<u32> {
    if os.os_type != TargetOS::Darwin {
        return None;
    }
    require_darwin_kernel_major(os).ok()
}

/// Extract the Darwin kernel major version, returning [`Error::DarwinKernelVersion`]
/// if `os.version` is missing or cannot be parsed.
pub fn require_darwin_kernel_major(os: &OsSpec) -> Result<u32> {
    let Some(ver) = os.version.as_deref() else {
        return Err(Error::DarwinKernelVersion {
            detail: "`uname -r` returned no output".to_string(),
        });
    };
    let major = ver.split('.').next().unwrap_or("");
    if major.is_empty() || !major.chars().all(|c| c.is_ascii_digit()) {
        return Err(Error::DarwinKernelVersion {
            detail: format!("unexpected version string {ver:?}"),
        });
    }
    major
        .parse::<u32>()
        .map_err(|e| Error::DarwinKernelVersion {
            detail: format!("unexpected version string {ver:?}: {e}"),
        })
}

/// Resolve the published plugin archive filename for `plugin` at `runtime` on `platform`.
///
/// On macOS (`darwin_<arch>`), tries `darwin_<arch>` first, then `darwin_<k>-<arch>`
/// from `darwin_major` down to [`MIN_DARWIN_KERNEL_MAJOR`] (22).
/// On Linux and Windows, checks only `platform`.
pub fn resolve_plugin_archive(
    files: &[String],
    plugin: &str,
    runtime: &str,
    platform: &str,
    darwin_major: Option<u32>,
) -> Result<String> {
    let is_zip = platform.starts_with("windows_");
    if let Some(raw_arch) = platform.strip_prefix("darwin_") {
        let arch = raw_arch.split_once('-').map_or(raw_arch, |(_, a)| a);
        let unversioned_platform = format!("darwin_{arch}");
        let primary = plugin_archive_name(plugin, runtime, &unversioned_platform, false);
        if files.iter().any(|f| f == &primary) {
            return Ok(primary);
        }
        if let Some(major) = darwin_major {
            for k in (MIN_DARWIN_KERNEL_MAJOR..=major).rev() {
                let candidate_platform = format!("darwin_{k}-{arch}");
                let archive = plugin_archive_name(plugin, runtime, &candidate_platform, false);
                if files.iter().any(|f| f == &archive) {
                    return Ok(archive);
                }
            }
        } else if files
            .iter()
            .any(|f| is_versioned_darwin_archive(f, plugin, runtime, arch))
        {
            return Err(Error::DarwinKernelVersion {
                detail: "missing Darwin kernel major version".to_string(),
            });
        }
        return Err(Error::PluginNotPublished {
            plugin: plugin.to_string(),
            version: runtime.to_string(),
            platform: unversioned_platform,
            hint: String::new(),
        });
    }
    let primary = plugin_archive_name(plugin, runtime, platform, is_zip);
    if files.iter().any(|f| f == &primary) {
        return Ok(primary);
    }
    Err(Error::PluginNotPublished {
        plugin: plugin.to_string(),
        version: runtime.to_string(),
        platform: platform.to_string(),
        hint: String::new(),
    })
}

/// Compute the plugin platform key for a given OS spec and target WasmEdge runtime version.
///
/// Rules:
/// - macOS: darwin_<darwin-major>-<arch> when available (fallback: darwin_<arch>)
/// - Windows: windows_x86_64 on x86_64
/// - Linux (glibc): only tags in the bundled release inventory are available offline.
///
/// For other Linux tags this returns [`Error::RuntimeNotPublished`] even if
/// the archive exists online. Use [`crate::api::WasmEdgeApiClient::runtime_asset`]
/// and its `linux_platform` field for live resolution.
pub fn plugin_platform_key(os: &OsSpec, runtime_version: &Version) -> Result<String> {
    platform_for_release(os, runtime_version, &[])
}

pub(crate) fn platform_for_release(
    os: &OsSpec,
    version: &Version,
    files: &[String],
) -> Result<String> {
    match os.os_type {
        TargetOS::Darwin => {
            let darwin_arch = arch_to_darwin_string(&os.arch);
            if files.is_empty() {
                if let Some(major) = darwin_kernel_major(os) {
                    return Ok(format!("darwin_{major}-{darwin_arch}"));
                }
            }
            // Release-aware callers resolve darwin_<k>-<arch> per plugin.
            Ok(format!("darwin_{darwin_arch}"))
        }
        TargetOS::Windows => match os.arch {
            TargetArch::X86_64 => Ok("windows_x86_64".to_string()),
            _ => Err(Error::UnsupportedPlatform {
                os: "Windows".to_string(),
                arch: format!("{:?}", os.arch),
            }),
        },
        TargetOS::Linux | TargetOS::Ubuntu => {
            let platform = LinuxPlatform::resolve(version, os.os_type, os.arch, false, files)?;
            linux_plugin_platform_key(os, platform)
        }
    }
}

/// Use the complete recorded key, including the target architecture.
pub fn linux_plugin_platform_key(os: &OsSpec, platform: LinuxPlatform) -> Result<String> {
    if !matches!(os.libc.kind, LibcKind::Glibc) {
        return Err(Error::UnsupportedPlatform {
            os: format!("{:?}", os.os_type),
            arch: format!("{:?}", os.arch),
        });
    }
    Ok(platform.key().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{plugin_archive_url, Checksums};
    use crate::system::spec::LibcSpec;

    fn darwin_os(arch: TargetArch, version: Option<&str>) -> OsSpec {
        OsSpec {
            os_type: TargetOS::Darwin,
            arch,
            distro: None,
            version: version.map(str::to_owned),
            kernel: None,
            libc: LibcSpec {
                kind: LibcKind::Unknown,
                version: None,
            },
        }
    }

    #[test]
    fn resolve_plugin_archive_handles_0_18_1_mixed_darwin_assets_and_agrees_with_url_and_checksum()
    {
        let tag = "0.18.1";
        let files = vec![
            "WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasmedge_image-0.18.1-darwin_24-arm64.tar.gz".to_owned(),
        ];
        let os = darwin_os(TargetArch::Aarch64, Some("25.1.0"));
        let major = darwin_kernel_major(&os);
        assert_eq!(major, Some(25));

        let ggml = resolve_plugin_archive(&files, "wasi_nn-ggml", tag, "darwin_arm64", major)
            .expect("wasi_nn-ggml archive");
        let image = resolve_plugin_archive(&files, "wasmedge_image", tag, "darwin_arm64", major)
            .expect("wasmedge_image archive");

        assert_eq!(ggml, files[0]);
        assert_eq!(image, files[1]);

        let digest = "ab".repeat(32);
        let sums = Checksums::new(tag, format!("{digest}  {ggml}\n{digest}  {image}"));
        assert_eq!(sums.get(&ggml).unwrap(), digest);
        assert_eq!(sums.get(&image).unwrap(), digest);
        assert_eq!(
            plugin_archive_url(tag, &ggml).unwrap().as_str(),
            "https://github.com/WasmEdge/WasmEdge/releases/download/0.18.1/WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz"
        );
        assert_eq!(
            plugin_archive_url(tag, &image).unwrap().as_str(),
            "https://github.com/WasmEdge/WasmEdge/releases/download/0.18.1/WasmEdge-plugin-wasmedge_image-0.18.1-darwin_24-arm64.tar.gz"
        );
    }

    #[test]
    fn resolve_plugin_archive_prefers_unversioned_darwin_when_both_exist() {
        let tag = "0.18.1";
        let files = vec![
            "WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_25-arm64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz".to_owned(),
        ];
        let archive =
            resolve_plugin_archive(&files, "wasi_nn-ggml", tag, "darwin_arm64", Some(25)).unwrap();
        assert_eq!(archive, files[1]);
    }

    #[test]
    fn resolve_plugin_archive_stops_at_darwin_22_and_errors_on_no_match() {
        let tag = "0.18.1";
        let only_21 =
            vec!["WasmEdge-plugin-wasmedge_image-0.18.1-darwin_21-arm64.tar.gz".to_owned()];
        let err = resolve_plugin_archive(&only_21, "wasmedge_image", tag, "darwin_arm64", Some(25))
            .unwrap_err();
        assert!(matches!(err, Error::PluginNotPublished { .. }), "{err:?}");

        let at_22 = vec!["WasmEdge-plugin-wasmedge_image-0.18.1-darwin_22-arm64.tar.gz".to_owned()];
        let ok = resolve_plugin_archive(&at_22, "wasmedge_image", tag, "darwin_arm64", Some(25))
            .unwrap();
        assert_eq!(ok, at_22[0]);
    }

    #[test]
    fn resolve_plugin_archive_supports_darwin_x86_64() {
        let tag = "0.18.1";
        let files = vec![
            "WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_x86_64.tar.gz".to_owned(),
            "WasmEdge-plugin-wasmedge_image-0.18.1-darwin_24-x86_64.tar.gz".to_owned(),
        ];
        assert_eq!(
            resolve_plugin_archive(&files, "wasi_nn-ggml", tag, "darwin_x86_64", Some(25)).unwrap(),
            files[0]
        );
        assert_eq!(
            resolve_plugin_archive(&files, "wasmedge_image", tag, "darwin_x86_64", Some(25))
                .unwrap(),
            files[1]
        );
    }

    #[test]
    fn missing_or_unparseable_darwin_kernel_version_does_not_report_plugin_not_published() {
        for bad_version in [None, Some(""), Some("invalid"), Some(".1.0")] {
            let os = darwin_os(TargetArch::Aarch64, bad_version);
            let err = require_darwin_kernel_major(&os).unwrap_err();
            assert!(
                matches!(err, Error::DarwinKernelVersion { .. }),
                "expected DarwinKernelVersion for {bad_version:?}, got {err:?}"
            );
        }

        let unversioned_files =
            vec!["WasmEdge-plugin-wasi_nn-ggml-0.18.1-darwin_arm64.tar.gz".to_owned()];
        assert_eq!(
            resolve_plugin_archive(
                &unversioned_files,
                "wasi_nn-ggml",
                "0.18.1",
                "darwin_arm64",
                None
            )
            .unwrap(),
            unversioned_files[0]
        );

        let fallback_files =
            vec!["WasmEdge-plugin-wasmedge_image-0.18.1-darwin_24-arm64.tar.gz".to_owned()];
        let err = resolve_plugin_archive(
            &fallback_files,
            "wasmedge_image",
            "0.18.1",
            "darwin_arm64",
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::DarwinKernelVersion { .. }),
            "expected DarwinKernelVersion, got {err:?}"
        );

        let linux_only_files =
            vec!["WasmEdge-plugin-wasi_nn-openvino-0.18.1-ubuntu20.04_x86_64.tar.gz".to_owned()];
        let err = resolve_plugin_archive(
            &linux_only_files,
            "wasi_nn-openvino",
            "0.18.1",
            "darwin_arm64",
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::PluginNotPublished { .. }),
            "expected PluginNotPublished for Linux-only plugin, got {err:?}"
        );
    }

    #[test]
    fn resolve_plugin_archive_never_builds_double_kernel_prefix_if_given_versioned_key() {
        let tag = "0.18.1";
        let files = vec!["WasmEdge-plugin-wasmedge_image-0.18.1-darwin_24-arm64.tar.gz".to_owned()];
        let resolved =
            resolve_plugin_archive(&files, "wasmedge_image", tag, "darwin_25-arm64", Some(25))
                .unwrap();
        assert_eq!(resolved, files[0]);
    }
}
