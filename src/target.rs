use clap::ValueEnum;
use serde::Serialize;

pub mod linux;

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
                Self::from_os_release(
                    &std::fs::read_to_string("/etc/os-release").unwrap_or_default(),
                )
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

impl TargetOS {
    /// `Ubuntu` for Ubuntu 20.04 or later as named by an os-release file, and
    /// `Linux` for every other distribution, Ubuntu derivatives included.
    #[cfg(any(target_os = "linux", test))]
    fn from_os_release(os_release: &str) -> Self {
        let mut id = None;
        let mut version_id = None;
        for line in os_release.lines() {
            if let Some((key, value)) = line.split_once('=') {
                let value = value.trim();
                let value = ['"', '\'']
                    .into_iter()
                    .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote))
                    .unwrap_or(value);
                match key.trim() {
                    "ID" => id = Some(value),
                    "VERSION_ID" => version_id = Some(value),
                    _ => {}
                }
            }
        }
        let version = version_id
            .and_then(|version| version.split_once('.'))
            .and_then(|(major, minor)| {
                Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?))
            });
        match (id, version) {
            (Some("ubuntu"), Some(version)) if version >= (20, 4) => Self::Ubuntu,
            _ => Self::Linux,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum, Serialize, Default, PartialEq, Eq)]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ubuntu_20_04_or_later_is_detected_as_ubuntu() {
        let cases = [
            (
                "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\n",
                TargetOS::Ubuntu,
            ),
            ("ID=ubuntu\nVERSION_ID=20.04\n", TargetOS::Ubuntu),
            ("ID='ubuntu'\nVERSION_ID='24.04'\n", TargetOS::Ubuntu),
            ("ID='ubuntu'\nVERSION_ID='18.04'\n", TargetOS::Linux),
            ("ID='ubuntu\nVERSION_ID='24.04'\n", TargetOS::Linux),
            ("ID=ubuntu\nVERSION_ID=\"18.04\"\n", TargetOS::Linux),
            (
                "NAME=\"Linux Mint\"\nVERSION_ID=\"21.3\"\nID=linuxmint\nID_LIKE=\"ubuntu debian\"\n",
                TargetOS::Linux,
            ),
            ("ID=debian\nVERSION_ID=\"12\"\n", TargetOS::Linux),
            ("ID=ubuntu\n", TargetOS::Linux),
            ("", TargetOS::Linux),
        ];
        for (os_release, expected) in cases {
            assert_eq!(
                TargetOS::from_os_release(os_release),
                expected,
                "{os_release:?}"
            );
        }
    }
}
