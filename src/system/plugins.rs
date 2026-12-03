use crate::error::{Error, Result};
use crate::system::spec::{LibcKind, OsSpec};
use crate::target::{LinuxBuild, TargetArch, TargetOS};
use semver::Version;

/// Convert architecture to string representation.
fn arch_to_string(arch: &TargetArch) -> &'static str {
    match arch {
        TargetArch::X86_64 => "x86_64",
        TargetArch::Aarch64 => "aarch64",
    }
}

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
/// - Linux (glibc): the key of the build `install` prefers, see [`linux_plugin_platform_key`]
pub fn plugin_platform_key(os: &OsSpec, runtime_version: &Version) -> Result<String> {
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
        TargetOS::Linux | TargetOS::Ubuntu => linux_plugin_platform_key(
            os,
            LinuxBuild::preferred(os.os_type, os.arch, runtime_version),
            runtime_version,
        ),
    }
}

/// Plugin platform key for a runtime installed from the Linux `build` (glibc only):
/// - Ubuntu: ubuntu20.04_<arch>
/// - manylinux, <= 0.14.x: manylinux2014_<arch>
/// - manylinux, >= 0.15.x: manylinux_2_28_<arch>
pub fn linux_plugin_platform_key(
    os: &OsSpec,
    build: LinuxBuild,
    runtime_version: &Version,
) -> Result<String> {
    if !matches!(os.libc.kind, LibcKind::Glibc) {
        return Err(Error::UnsupportedPlatform {
            os: format!("{:?}", os.os_type),
            arch: format!("{:?}", os.arch),
        });
    }
    let platform = match build {
        LinuxBuild::Ubuntu => "ubuntu20.04",
        LinuxBuild::Manylinux => {
            let rc_boundary =
                Version::parse("0.15.0-rc.0").map_err(|source| Error::SemVer { source })?;
            if runtime_version < &rc_boundary {
                "manylinux2014"
            } else {
                "manylinux_2_28"
            }
        }
    };
    Ok(format!("{platform}_{}", arch_to_string(&os.arch)))
}
