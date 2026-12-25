pub mod install;
pub mod list;
pub mod remove;
pub mod utils;
pub mod version;

use crate::cli::{CommandContext, CommandExecutor};
use crate::prelude::*;
use crate::system::OsSpec;
use crate::target::TargetOS;
use clap::{Parser, Subcommand};
use install::PluginInstallArgs;
use list::PluginListArgs;
use remove::PluginRemoveArgs;

#[derive(Debug, Parser)]
pub struct PluginCli {
    #[command(subcommand)]
    commands: PluginCommands,
}

#[derive(Debug, Subcommand)]
pub enum PluginCommands {
    /// Install the specified WasmEdge plugin(s)
    Install(PluginInstallArgs),
    /// List WasmEdge plugins available for the current runtime/platform (or all with --all)
    List(PluginListArgs),
    /// Uninstall the specified WasmEdge plugin(s)
    Remove(PluginRemoveArgs),
}

impl CommandExecutor for PluginCli {
    async fn execute(self, ctx: CommandContext) -> Result<()> {
        match self.commands {
            PluginCommands::Install(args) => args.execute(ctx).await,
            PluginCommands::List(args) => args.execute(ctx).await,
            PluginCommands::Remove(args) => args.execute(ctx).await,
        }
    }
}

/// A managed runtime's platform always takes precedence over host detection.
/// Linux installations without a record cannot safely be paired with plugins.
fn installed_platform(
    root: &cap_std::fs::Dir,
    version: &semver::Version,
    os: &OsSpec,
) -> Result<String> {
    use super::runtime::{legacy_darwin_platform, recorded_platform, require_platform};
    use crate::system::plugins::{linux_plugin_platform_key, plugin_platform_key};
    if matches!(os.os_type, TargetOS::Linux | TargetOS::Ubuntu) {
        return linux_plugin_platform_key(os, require_platform(root, version)?);
    }
    let platform = match recorded_platform(root)? {
        Some(platform) => platform,
        None if os.os_type == TargetOS::Darwin => legacy_darwin_platform(root, version)?,
        None => return plugin_platform_key(os, version),
    };
    let (target_os, arch) = platform.target();
    if target_os != os.os_type {
        return Err(Error::UnsupportedPlatform {
            os: platform.key().into(),
            arch: format!("{arch:?}"),
        });
    }
    if target_os == TargetOS::Darwin {
        return Ok(platform.key().to_owned());
    }
    plugin_platform_key(&OsSpec { arch, ..os.clone() }, version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::runtime::{record_platform, test_macho_header, RecordedPlatform};
    use crate::system::{LibcKind, LibcSpec};
    use crate::target::TargetArch;

    fn darwin_host(arch: TargetArch) -> OsSpec {
        OsSpec {
            os_type: TargetOS::Darwin,
            arch,
            distro: None,
            version: None,
            kernel: None,
            libc: LibcSpec {
                kind: LibcKind::Unknown,
                version: None,
            },
        }
    }

    #[test]
    fn cross_installs_use_the_recorded_architecture_only_on_the_target_os() {
        let version = semver::Version::new(0, 18, 1);
        let mut host = darwin_host(TargetArch::Aarch64);
        let key = |platform, os: &OsSpec| {
            let root = cap_tempfile::tempdir(cap_std::ambient_authority()).unwrap();
            if let Some(platform) = platform {
                record_platform(&root, platform).unwrap();
            }
            installed_platform(&root, &version, os)
        };
        let mac_arm = Some(RecordedPlatform::Darwin(TargetArch::Aarch64));
        let mac_x86 = Some(RecordedPlatform::Darwin(TargetArch::X86_64));
        let windows = Some(RecordedPlatform::Windows);

        assert!(key(None, &host).is_err());
        assert_eq!(key(mac_arm, &host).unwrap(), "darwin_arm64");
        assert_eq!(key(mac_x86, &host).unwrap(), "darwin_x86_64");
        host.version = Some("23.4.0".into());
        assert_eq!(key(mac_x86, &host).unwrap(), "darwin_x86_64");
        assert!(matches!(
            key(windows, &host),
            Err(Error::UnsupportedPlatform { .. })
        ));

        host.os_type = TargetOS::Windows;
        host.version = None;
        assert_eq!(key(windows, &host).unwrap(), "windows_x86_64");
        host.arch = TargetArch::X86_64;
        assert_eq!(key(None, &host).unwrap(), "windows_x86_64");
        assert!(matches!(
            key(mac_x86, &host),
            Err(Error::UnsupportedPlatform { .. })
        ));
    }

    #[test]
    fn unmarked_darwin_runtime_uses_the_binary_architecture_for_plugins() {
        let root = cap_tempfile::tempdir(cap_std::ambient_authority()).unwrap();
        root.create_dir("bin").unwrap();
        let version = semver::Version::new(0, 18, 1);
        for (host, runtime, expected) in [
            (TargetArch::Aarch64, TargetArch::X86_64, "darwin_x86_64"),
            (TargetArch::X86_64, TargetArch::Aarch64, "darwin_arm64"),
        ] {
            root.write("bin/wasmedge", test_macho_header(runtime))
                .unwrap();
            assert_eq!(
                installed_platform(&root, &version, &darwin_host(host)).unwrap(),
                expected
            );
            assert!(!root.exists(crate::constants::PLATFORM_MARKER));
        }
    }
}
