pub mod install;
pub mod list;
pub mod remove;
pub mod utils;
pub mod version;

use crate::cli::{CommandContext, CommandExecutor};
use crate::prelude::*;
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
    os: &crate::system::OsSpec,
) -> Result<String> {
    use super::runtime::{recorded_platform, require_platform};
    use crate::system::plugins::{linux_plugin_platform_key, plugin_platform_key};
    use crate::target::TargetOS;
    if matches!(os.os_type, TargetOS::Linux | TargetOS::Ubuntu) {
        return linux_plugin_platform_key(os, require_platform(root, version)?);
    }
    if let Some(platform) = recorded_platform(root)? {
        return Err(Error::UnsupportedPlatform {
            os: platform.key().into(),
            arch: format!("{:?}", platform.target().1),
        });
    }
    plugin_platform_key(os, version)
}
