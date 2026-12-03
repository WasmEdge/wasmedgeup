use crate::api::{plugin_asset_url, PluginAssetInfo, WasmEdgeApiClient};
use crate::cli::{CommandContext, CommandExecutor};
use crate::commands::{
    resolve_normalized_install_path,
    runtime::{
        installed_linux_build, latest_usable_managed_version, open_install_root, open_versions_root,
    },
};
use crate::prelude::*;
use crate::system;
use crate::system::plugins::{linux_plugin_platform_key, plugin_platform_key};
use crate::system::spec::{CpuClass, CpuFeature, SystemSpec};
use crate::system::OsSpec;
use crate::target::{LinuxBuild, TargetOS};
use clap::Args;
use std::cmp::Ordering;
use std::collections::HashSet;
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
    /// Pick the runtime tag: explicit `--runtime` wins; with `--path`, the
    /// latest runtime installed there, which `plugin install --path` targets;
    /// otherwise we ask `wasmedge --version` on PATH. Returns `RuntimeNotFound`
    /// if PATH yields no value so the caller can surface an install hint.
    ///
    /// Takes `runtime_arg` by value to preserve the short-circuit
    /// behaviour PR #265 fixed: passing `--runtime` must not pay for a
    /// `wasmedge --version` subprocess spawn.
    fn resolve_runtime_tag(runtime_arg: Option<String>, path: Option<&Path>) -> Result<String> {
        if let Some(r) = runtime_arg {
            return Ok(r);
        }
        if let Some(path) = path {
            return latest_installed_runtime(path);
        }
        match system::toolchain::get_installed_wasmedge_version() {
            Some(v) => Ok(v),
            None => {
                eprintln!(
                    "WasmEdge runtime not found. Install a runtime first \
                    (e.g., wasmedgeup install 0.15.0)."
                );
                Err(Error::RuntimeNotFound)
            }
        }
    }
}

impl CommandExecutor for PluginListArgs {
    async fn execute(self, ctx: CommandContext) -> Result<()> {
        let spec = system::detect();
        let runtime = Self::resolve_runtime_tag(self.runtime, self.path.as_deref())?;
        let platform = resolve_platform_key(&runtime, &spec.os, self.path)?;

        let hints = PluginHints::from_spec(&spec);
        let assets = fetch_release_assets_or_warn(&ctx.client, &runtime).await;
        let candidates = collect_plugin_candidates(&assets, &runtime, &hints, self.name.as_deref());

        let mut rows = build_direct_rows(&assets, &runtime, &platform, self.name.as_deref());

        if rows.is_empty() && self.all {
            rows = build_probe_rows(&ctx.client, &candidates, &runtime, &platform, &hints).await?;
        }

        rows.sort_by(|a, b| match a.name.cmp(&b.name) {
            Ordering::Equal => version_desc(&a.version, &b.version),
            other => other,
        });

        print_plugin_table(&rows, &runtime, &platform, self.all);
        Ok(())
    }
}

#[derive(Debug)]
struct Row {
    name: String,
    version: String,
    status: String,
}

/// Host hints that bias plugin ordering: the CUDA-first / noavx-preferred
/// heuristics only make sense in context of the machine we're running on.
struct PluginHints {
    cuda: bool,
    noavx: bool,
}

impl PluginHints {
    fn from_spec(spec: &SystemSpec) -> Self {
        let cuda = spec.accelerators.cuda_available;
        let noavx = matches!(spec.cpu.class, CpuClass::NoAvx)
            || !spec.cpu.features.contains(&CpuFeature::AVX);
        Self { cuda, noavx }
    }
}

/// Parse `runtime` as semver and compute the platform key for plugin
/// archives; both failures print a user-facing message before returning.
/// A runtime installed under `path` lists the plugins of its own build.
fn resolve_platform_key(runtime: &str, os: &OsSpec, path: Option<PathBuf>) -> Result<String> {
    let v = semver::Version::parse(runtime).map_err(|source| {
        eprintln!("Invalid runtime version '{runtime}' (expected semver like 0.15.0)");
        Error::SemVer { source }
    })?;
    match installed_build(path, &v, os)? {
        Some(build) => linux_plugin_platform_key(os, build, &v),
        None => plugin_platform_key(os, &v),
    }
    .inspect_err(|e| eprintln!("{e}"))
}

/// The latest runtime wasmedgeup installed under `path`.
fn latest_installed_runtime(path: &Path) -> Result<String> {
    let install_path = resolve_normalized_install_path(Some(path.to_path_buf()))?;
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

/// The Linux build of `version` when wasmedgeup installed it under `path`,
/// or `None` when it is not installed there or the host is not Linux.
fn installed_build(
    path: Option<PathBuf>,
    version: &semver::Version,
    os: &OsSpec,
) -> Result<Option<LinuxBuild>> {
    if !matches!(os.os_type, TargetOS::Linux | TargetOS::Ubuntu) {
        return Ok(None);
    }
    installed_linux_build(&resolve_normalized_install_path(path)?, version)
}

/// Query GitHub's releases API; a failure is logged but not propagated —
/// the command degrades gracefully to an empty list in that case.
async fn fetch_release_assets_or_warn(
    client: &WasmEdgeApiClient,
    runtime: &str,
) -> Vec<PluginAssetInfo> {
    match client.github_release_assets(runtime).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, tag = %runtime, "failed to fetch plugin release assets");
            eprintln!("failed to fetch release assets for tag {runtime}: {e}");
            Vec::new()
        }
    }
}

/// Distinct plugin names present in `assets` for `runtime`, filtered by
/// `name_filter` when set, then sorted by [`order_plugins`] which biases
/// toward hardware-appropriate ggml variants.
fn collect_plugin_candidates(
    assets: &[PluginAssetInfo],
    runtime: &str,
    hints: &PluginHints,
    name_filter: Option<&str>,
) -> Vec<String> {
    let mut name_set: HashSet<String> = HashSet::new();
    for a in assets {
        if a.version == runtime {
            name_set.insert(a.plugin.clone());
        }
    }
    let mut candidates: Vec<String> = name_set.into_iter().collect();
    if let Some(filter) = name_filter {
        candidates.retain(|p| p == filter);
    }
    candidates.sort_by(|a, b| order_plugins(a, b, hints.cuda, hints.noavx));
    candidates
}

/// Rows derived directly from GitHub asset metadata — no network
/// speculation. An asset qualifies when its tag matches `runtime`, its
/// platform is `platform`, and it passes the name filter.
fn build_direct_rows(
    assets: &[PluginAssetInfo],
    runtime: &str,
    platform: &str,
    name_filter: Option<&str>,
) -> Vec<Row> {
    assets
        .iter()
        .filter(|a| a.version == runtime)
        .filter(|a| a.platform == platform)
        .filter(|a| match name_filter {
            Some(filter) => a.plugin == filter,
            None => true,
        })
        .map(|a| Row {
            name: a.plugin.clone(),
            version: a.version.clone(),
            status: "available".to_string(),
        })
        .collect()
}

/// When `--all` is set and no direct rows exist, probe speculative URLs
/// (tar.gz + zip for `platform`) per candidate so the user sees which
/// combinations exist and which don't.
async fn build_probe_rows(
    client: &WasmEdgeApiClient,
    candidates: &[String],
    runtime: &str,
    platform: &str,
    hints: &PluginHints,
) -> Result<Vec<Row>> {
    let mut rows: Vec<Row> = Vec::new();
    for name in candidates {
        for probe in probes_for(name, hints) {
            let url_targz = plugin_asset_url(probe, runtime, platform, false)?;
            let url_zip = plugin_asset_url(probe, runtime, platform, true)?;
            let available = client.head_ok(url_targz).await || client.head_ok(url_zip).await;
            rows.push(Row {
                name: probe.to_string(),
                version: runtime.to_string(),
                status: if available {
                    format!("available ({platform})")
                } else {
                    format!("not found ({platform})")
                },
            });
        }
    }
    Ok(rows)
}

/// Which name variants to try for a given plugin base name. For the ggml
/// plugin we prefer cuda or noavx variants when the host hints indicate
/// they'd work better; other plugins just probe themselves.
fn probes_for<'a>(name: &'a str, hints: &PluginHints) -> Vec<&'a str> {
    if name == "wasi_nn-ggml" {
        if hints.cuda {
            vec!["wasi_nn-ggml-cuda", "wasi_nn-ggml"]
        } else if hints.noavx {
            vec!["wasi_nn-ggml-noavx", "wasi_nn-ggml"]
        } else {
            vec!["wasi_nn-ggml"]
        }
    } else {
        vec![name]
    }
}

fn print_plugin_table(rows: &[Row], runtime: &str, platform: &str, show_missing_hint: bool) {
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
        println!("{:<NAME_W$} {:<VER_W$} {}", r.name, r.version, r.status,);
    }
}

fn version_desc(a: &str, b: &str) -> Ordering {
    match (semver::Version::parse(a), semver::Version::parse(b)) {
        (Ok(va), Ok(vb)) => vb.cmp(&va),
        _ => b.cmp(a),
    }
}

fn order_plugins(a: &str, b: &str, cuda: bool, noavx: bool) -> Ordering {
    let rank = |name: &str| -> i32 {
        if cuda && name.contains("ggml-cuda") {
            return 0;
        }
        if noavx && name.contains("ggml-noavx") {
            return 1;
        }
        if name.contains("ggml") {
            return 2;
        }
        3
    };
    rank(a).cmp(&rank(b)).then(a.cmp(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::runtime::record_linux_build;
    use crate::system::{LibcKind, LibcSpec};
    use crate::target::{TargetArch, TargetOS};
    use cap_std::{ambient_authority, fs::Dir};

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
    fn platform_follows_the_installed_runtime_build() {
        let root = tempfile::tempdir().unwrap();
        let version_dir = root.path().join("versions").join("0.17.2");
        std::fs::create_dir_all(version_dir.join("bin")).unwrap();
        std::fs::write(version_dir.join("bin").join("wasmedge"), "runtime").unwrap();
        let ubuntu = ubuntu_x86_64();
        let key = |runtime: &str| {
            resolve_platform_key(runtime, &ubuntu, Some(root.path().to_path_buf())).unwrap()
        };

        assert_eq!(key("0.17.2"), "manylinux_2_28_x86_64");
        let version_root = Dir::open_ambient_dir(&version_dir, ambient_authority()).unwrap();
        record_linux_build(&version_root, LinuxBuild::Ubuntu).unwrap();
        assert_eq!(key("0.17.2"), "ubuntu20.04_x86_64");
        assert_eq!(key("0.18.1"), "ubuntu20.04_x86_64");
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
            resolve_platform_key("0.17.2", &ubuntu_x86_64(), Some(root.path().to_path_buf())),
            Err(Error::InvalidPath { .. })
        ));
    }
}
