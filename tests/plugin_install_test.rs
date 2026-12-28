use std::path::{Path, PathBuf};

use tempfile::{tempdir, TempDir};
use wasmedgeup::{
    api::WasmEdgeApiClient,
    cli::{CommandContext, CommandExecutor},
    commands::install::InstallArgs,
    commands::plugin::{install::PluginInstallArgs, version::PluginVersion},
    error::Error,
    system,
};

mod test_utils;
use serial_test::serial;
use test_utils::setup_test_environment;

async fn execute_runtime_install(version: String, install_dir: &Path, tmpdir: &TempDir) {
    let args = InstallArgs {
        version,
        path: Some(install_dir.to_path_buf()),
        tmpdir: Some(tmpdir.path().to_path_buf()),
        os: None,
        arch: None,
        no_verify: false,
    };

    let client = WasmEdgeApiClient::default();
    let ctx = CommandContext {
        client,
        no_progress: false,
    };

    args.execute(ctx).await.expect("runtime install failed");
}

async fn execute_plugin_install(
    plugins: Vec<PluginVersion>,
    install_dir: PathBuf,
    tmpdir_path: &Path,
    runtime: Option<String>,
    no_verify: bool,
) {
    // Borrow the tmpdir path: the TempDir owner must outlive this helper so
    // post-install assertions in the caller can read the install layout —
    // moving the TempDir in here would drop it (and wipe install_dir's
    // backing directory) before the caller's filesystem checks ran.
    let args = PluginInstallArgs {
        plugins,
        tmpdir: Some(tmpdir_path.to_path_buf()),
        runtime,
        path: Some(install_dir.clone()),
        no_verify,
    };

    let client = WasmEdgeApiClient::default();
    let ctx = CommandContext {
        client,
        no_progress: false,
    };

    args.execute(ctx).await.expect("plugin install failed");

    assert!(install_dir.exists());
    let plugin_dir = install_dir.join("plugin");
    assert!(
        plugin_dir.exists(),
        "plugin directory not found: {}",
        plugin_dir.display()
    );
}

use wasmedgeup::system::plugins::plugin_platform_key;
use wasmedgeup::target::{TargetArch, TargetOS};

/// Shared smoke-test orchestration for `wasmedgeup plugin install` against
/// the live release. Toggles the `--no-verify` flag so we exercise both the
/// checksum-verifying default and the explicit-skip path.
async fn run_plugin_install_smoke(no_verify: bool) {
    let tmpdir = tempdir().unwrap();
    let install_dir = tmpdir.path().join("install_target");

    let (_tempdir, _test_home) = setup_test_environment();

    let version = "latest".to_string();
    execute_runtime_install(version.clone(), &install_dir, &tmpdir).await;

    let client = WasmEdgeApiClient::default();
    let resolved_version = client
        .resolve_version(&version)
        .await
        .expect("resolve latest failed");

    let specs = system::detect();
    let key = if cfg!(unix) {
        let marker = install_dir
            .join("versions")
            .join(resolved_version.to_string())
            .join(wasmedgeup::constants::PLATFORM_MARKER);
        std::fs::read_to_string(marker)
            .unwrap()
            .trim_end()
            .to_owned()
    } else {
        plugin_platform_key(&specs.os, &resolved_version).expect("compute plugin platform key")
    };
    let candidates = [
        "wasi_crypto",
        "wasmedge_zlib",
        "wasi_nn-ggml",
        "wasi_logging",
    ];
    let http = reqwest::Client::new();
    let mut chosen: Option<String> = None;
    for name in candidates {
        let ext = if matches!(specs.os.os_type, TargetOS::Windows) {
            "zip"
        } else {
            "tar.gz"
        };
        let url = format!(
            "https://github.com/WasmEdge/WasmEdge/releases/download/{ver}/WasmEdge-plugin-{name}-{ver}-{key}.{ext}",
            ver = resolved_version,
            name = name,
            key = key,
            ext = ext,
        );
        if let Ok(resp) = http.head(&url).send().await {
            if resp.status().is_success() {
                chosen = Some(name.to_string());
                break;
            }
        }
    }
    let Some(plugin_name) = chosen else {
        eprintln!(
            "No plugin asset available for version {} and key {}; skipping",
            resolved_version, key
        );
        return;
    };

    let plugins = vec![PluginVersion::Name(plugin_name.clone())];
    execute_plugin_install(
        plugins,
        install_dir.clone(),
        tmpdir.path(),
        Some(resolved_version.to_string()),
        no_verify,
    )
    .await;

    // tmpdir is still alive here — the helper borrowed its path. We can now
    // inspect the on-disk install layout to confirm a plugin shared object
    // actually landed in `versions/<ver>/plugin/`. Skipping this assertion
    // (as the previous version did via a silent eprintln) hid both real
    // install failures and the buggy "TempDir dropped before scan" lifecycle
    // that produced this fix.
    let plugin_dir = install_dir
        .join("versions")
        .join(resolved_version.to_string())
        .join("plugin");
    let entries = std::fs::read_dir(&plugin_dir)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", plugin_dir.display()));
    let mut found = false;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        #[cfg(target_os = "linux")]
        if name.starts_with("libwasmedgePlugin") && name.ends_with(".so") {
            found = true;
            break;
        }
        #[cfg(target_os = "macos")]
        if name.starts_with("libwasmedgePlugin") && name.ends_with(".dylib") {
            found = true;
            break;
        }
        #[cfg(target_os = "windows")]
        if name.starts_with("wasmedgePlugin") && name.ends_with(".dll") {
            found = true;
            break;
        }
    }
    assert!(
        found,
        "plugin install reported success but no plugin shared object \
        was placed under {} (no_verify={no_verify})",
        plugin_dir.display(),
    );
    // Keep tmpdir alive until the assertion runs; it drops at scope exit.
    drop(tmpdir);
}

#[tokio::test]
#[serial]
async fn test_plugin_install_latest_runtime() {
    // Default path: SHA256SUM is fetched and the archive is verified before
    // extraction.
    run_plugin_install_smoke(false).await;
}

#[tokio::test]
#[serial]
async fn test_plugin_install_latest_runtime_no_verify() {
    // `--no-verify` path: install must still succeed (extract + copy plugin
    // shared objects) without performing the checksum lookup. Locks in the
    // flag's behavior so a future regression that, say, runs verification
    // unconditionally would fail this test.
    run_plugin_install_smoke(true).await;
}

// 0.18.1 ships both Darwin architectures. Check the files directly so the
// test can catch a successful download of the wrong plugin without Rosetta.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "downloads the 0.18.1 runtime and wasi_nn-ggml from GitHub Releases"]
fn macos_plugin_and_reinstall_follow_the_selected_architecture() {
    use std::{fs, process::Command};

    let home = tempdir().unwrap();
    let root = home.path().join("install");
    let runtime = root.join("versions/0.18.1");
    let marker = runtime.join(wasmedgeup::constants::PLATFORM_MARKER);
    let arch = match TargetArch::default() {
        TargetArch::Aarch64 => "x86_64",
        TargetArch::X86_64 => "arm64",
    };
    let key = format!("darwin_{arch}");
    let run = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_wasmedgeup"))
            .env("HOME", home.path())
            .env("ZDOTDIR", home.path())
            .env("XDG_CONFIG_HOME", home.path().join(".config"))
            .env("SHELL", "/bin/sh")
            .args(args)
            .arg("--path")
            .arg(&root)
            .output()
            .unwrap();
        assert!(result.status.success(), "{args:?}: {result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let check_arch = |path: &str| {
        let result = Command::new("lipo")
            .arg("-archs")
            .arg(runtime.join(path))
            .output()
            .unwrap();
        assert!(result.status.success(), "{path}: {result:?}");
        assert_eq!(
            String::from_utf8_lossy(&result.stdout).trim(),
            arch,
            "{path}"
        );
    };

    run(&["install", "0.18.1", "--arch", arch]);
    assert_eq!(fs::read_to_string(&marker).unwrap(), format!("{key}\n"));
    check_arch("bin/wasmedge");
    let list = run(&[
        "plugin",
        "list",
        "--runtime",
        "0.18.1",
        "--name",
        "wasi_nn-ggml",
    ]);
    assert!(list.contains(&format!("Platform: {key}")), "{list}");
    run(&["plugin", "install", "wasi_nn-ggml", "--runtime", "0.18.1"]);
    check_arch("plugin/libwasmedgePluginWasiNN.dylib");

    // Simulate a pre-record installation and migrate it without --arch.
    fs::remove_file(&marker).unwrap();
    run(&["install", "0.18.1"]);
    assert_eq!(fs::read_to_string(marker).unwrap(), format!("{key}\n"));
    check_arch("bin/wasmedge");
    check_arch("plugin/libwasmedgePluginWasiNN.dylib");
}

#[tokio::test]
#[serial]
async fn test_plugin_install_rejects_unowned_semver_directory_before_download() {
    let tmpdir = tempdir().unwrap();
    let install_dir = tmpdir.path().join("install_target");
    let foreign_version = install_dir.join("versions/9.9.9");
    tokio::fs::create_dir_all(&foreign_version).await.unwrap();
    let sentinel = foreign_version.join("unrelated");
    tokio::fs::write(&sentinel, "preserve me").await.unwrap();

    let args = PluginInstallArgs {
        plugins: vec![PluginVersion::Name("wasi_nn".to_string())],
        tmpdir: Some(tmpdir.path().to_path_buf()),
        runtime: Some("9.9.9".to_string()),
        path: Some(install_dir),
        no_verify: true,
    };
    let result = args.execute(CommandContext::default()).await;

    assert!(matches!(
        result,
        Err(wasmedgeup::error::Error::VersionNotFound { .. })
    ));
    assert_eq!(
        tokio::fs::read_to_string(sentinel).await.unwrap(),
        "preserve me"
    );
    assert!(!foreign_version.join("plugin").exists());
}

/// The hint `plugin install` gives when `plugin` is not published for a 0.18.1
/// runtime installed from manylinux on Linux.
async fn unpublished_plugin_hint(plugin: &str) -> String {
    let tmpdir = tempdir().unwrap();
    let install_dir = tmpdir.path().join("install_target");
    let bin = install_dir.join("versions").join("0.18.1").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("wasmedge"), "runtime").unwrap();

    #[cfg(unix)]
    std::fs::write(
        bin.parent()
            .unwrap()
            .join(wasmedgeup::constants::PLATFORM_MARKER),
        if cfg!(target_os = "macos") {
            match TargetArch::default() {
                TargetArch::Aarch64 => "darwin_arm64\n".to_owned(),
                TargetArch::X86_64 => "darwin_x86_64\n".to_owned(),
            }
        } else {
            format!("manylinux_2_28_{}\n", std::env::consts::ARCH)
        },
    )
    .unwrap();
    let args = PluginInstallArgs {
        plugins: vec![PluginVersion::Name(plugin.to_string())],
        tmpdir: Some(tmpdir.path().to_path_buf()),
        runtime: Some("0.18.1".to_string()),
        path: Some(install_dir),
        no_verify: false,
    };
    let ctx = CommandContext {
        client: WasmEdgeApiClient::default(),
        no_progress: true,
    };

    match args.execute(ctx).await {
        Err(Error::PluginNotPublished { hint, .. }) => hint,
        other => panic!("{plugin} is not published for this host: {other:?}"),
    }
}

#[tokio::test]
#[serial]
async fn test_plugin_install_reports_unpublished_plugin() {
    assert_eq!(
        unpublished_plugin_hint("wasmedgeup_no_such_plugin").await,
        ""
    );
}

#[tokio::test]
#[serial]
async fn test_plugin_install_suggests_the_ubuntu_build_publishing_the_plugin() {
    let hint = unpublished_plugin_hint("wasi_nn-openvino").await;
    let os = system::detect().os;
    if matches!(
        (os.os_type, os.arch),
        (TargetOS::Ubuntu, TargetArch::X86_64)
    ) {
        assert!(hint.contains("`wasmedgeup install 0.18.1 --path"), "{hint}");
    } else {
        assert_eq!(hint, "");
    }
}
