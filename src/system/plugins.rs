use crate::error::{Error, Result};
use crate::system::spec::{LibcKind, OsSpec};
use crate::target::{linux::LinuxPlatform, TargetArch, TargetOS};
use semver::Version;

/// Convert architecture to Darwin-specific string (arm64 vs aarch64).
fn arch_to_darwin_string(arch: &TargetArch) -> &'static str {
    match arch {
        TargetArch::Aarch64 => "arm64",
        TargetArch::X86_64 => "x86_64",
    }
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
            if let Some(ver) = &os.version {
                if let Some((major, _rest)) = ver.split_once('.') {
                    if !major.is_empty() && major.chars().all(|c| c.is_ascii_digit()) {
                        return Ok(format!("darwin_{major}-{darwin_arch}"));
                    }
                }
            }
            // Fallback to generic darwin_<arch>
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
