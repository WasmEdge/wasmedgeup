use clap::ValueEnum;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
pub enum TargetOS {
    Linux,
    Ubuntu,
    /// aliases: [darwin, macos]
    #[value(alias("macos"))]
    Darwin,
    Windows,
}

#[allow(clippy::derivable_impls)] // Not derivable: contains platform-specific logic on Linux
impl Default for TargetOS {
    fn default() -> Self {
        cfg_if::cfg_if! {
            if #[cfg(target_os = "linux")] {
                match get_ubuntu_version() {
                    Some((20, minor)) if minor >= 4 => Self::Ubuntu,
                    Some((major, _)) if major > 20 => Self::Ubuntu,
                    _ => Self::Linux
                }
            } else if #[cfg(target_os = "macos")] {
                Self::Darwin
            } else if #[cfg(target_os = "windows")] {
                Self::Windows
            } else {
                compile_error!("Unsupported target OS: '{}'", std::env::consts::OS);
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn get_ubuntu_version() -> Option<(u32, u32)> {
    use std::fs;

    macro_rules! unwrap_or_continue {
        ($expr:expr, $variant:ident) => {
            match $expr {
                $variant(v) => v,
                _ => continue,
            }
        };
    }

    let Ok(lsb_release) = fs::read_to_string("/etc/lsb-release") else {
        return None;
    };

    for line in lsb_release.lines() {
        let (key, value) = unwrap_or_continue!(line.split_once('='), Some);

        if key.eq_ignore_ascii_case("RELEASE") {
            let (major, minor) = unwrap_or_continue!(value.split_once('.'), Some);
            let major = unwrap_or_continue!(major.parse(), Ok);
            let minor = unwrap_or_continue!(minor.parse(), Ok);
            return Some((major, minor));
        }

        if key.eq_ignore_ascii_case("DESCRIPTION") && value.contains("Ubuntu 20.04") {
            return Some((20, 4));
        }
    }

    None
}

#[derive(Debug, Clone, Copy, ValueEnum, Serialize, Default)]
pub enum TargetArch {
    /// aliases: [x86_64, amd64]
    #[value(name = "x86_64", alias("amd64"))]
    #[cfg_attr(target_arch = "x86_64", default)]
    X86_64,

    /// aliases: [aarch64, arm64]
    #[value(alias("arm64"))]
    #[cfg_attr(target_arch = "aarch64", default)]
    Aarch64,
}

/// The Linux release build a runtime and its plugins are downloaded from.
///
/// Before 0.18 the manylinux build uses the pre-C++11 `std::string` ABI while
/// the Ubuntu build uses the C++11 one, so plugins must come from the same
/// build as the runtime they are loaded into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxBuild {
    Manylinux,
    Ubuntu,
}

impl LinuxBuild {
    /// The build `install` uses for `version` on a Linux `os`: the Ubuntu build
    /// on Ubuntu, which has x86_64 releases from 0.11.1 on and aarch64 releases
    /// from 0.13.5 on.
    pub fn preferred(os: TargetOS, arch: TargetArch, version: &semver::Version) -> Self {
        match (os, arch) {
            (TargetOS::Ubuntu, TargetArch::X86_64)
                if *version >= semver::Version::new(0, 11, 1) =>
            {
                Self::Ubuntu
            }
            (TargetOS::Ubuntu, TargetArch::Aarch64)
                if *version >= semver::Version::new(0, 13, 5) =>
            {
                Self::Ubuntu
            }
            _ => Self::Manylinux,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ubuntu_prefers_the_ubuntu_build() {
        let v = semver::Version::new(0, 18, 1);
        let cases = [
            (TargetOS::Ubuntu, TargetArch::X86_64, LinuxBuild::Ubuntu),
            (TargetOS::Ubuntu, TargetArch::Aarch64, LinuxBuild::Ubuntu),
            (TargetOS::Linux, TargetArch::X86_64, LinuxBuild::Manylinux),
            (TargetOS::Linux, TargetArch::Aarch64, LinuxBuild::Manylinux),
        ];
        for (os, arch, expected) in cases {
            assert_eq!(
                LinuxBuild::preferred(os, arch, &v),
                expected,
                "{os:?} {arch:?}"
            );
        }
    }

    #[test]
    fn ubuntu_aarch64_uses_the_ubuntu_build_from_0_13_5() {
        let ubuntu = |v| LinuxBuild::preferred(TargetOS::Ubuntu, TargetArch::Aarch64, &v);
        assert_eq!(
            ubuntu(semver::Version::new(0, 13, 4)),
            LinuxBuild::Manylinux
        );
        assert_eq!(ubuntu(semver::Version::new(0, 13, 5)), LinuxBuild::Ubuntu);
    }

    #[test]
    fn ubuntu_x86_64_uses_the_ubuntu_build_from_0_11_1() {
        let ubuntu = |v: &str| {
            LinuxBuild::preferred(
                TargetOS::Ubuntu,
                TargetArch::X86_64,
                &semver::Version::parse(v).unwrap(),
            )
        };
        assert_eq!(ubuntu("0.11.0"), LinuxBuild::Manylinux);
        assert_eq!(ubuntu("0.11.1-rc.1"), LinuxBuild::Manylinux);
        assert_eq!(ubuntu("0.11.1"), LinuxBuild::Ubuntu);
    }
}
