use semver::Version;
use wasmedgeup::api::{plugin_archive_name, WasmEdgeApiClient};
use wasmedgeup::system::{self, plugins::plugin_platform_key};
use wasmedgeup::target::TargetOS;

async fn runtime_platform(client: &WasmEdgeApiClient, runtime: &Version) -> String {
    let spec = system::detect();
    let asset = client
        .runtime_asset(runtime, None, spec.os.arch)
        .await
        .expect("runtime asset");
    match asset.linux_platform {
        Some(platform) => platform.key().to_owned(),
        None => plugin_platform_key(&spec.os, runtime).expect("platform key"),
    }
}

#[tokio::test]
async fn plugin_archive_matches_published_platform() {
    // All wasi_nn-ggml archives from the 0.15.0 release, independent of
    // the host's PATH and the unauthenticated GitHub API quota.
    let archives = [
        "WasmEdge-plugin-wasi_nn-ggml-0.15.0-darwin_arm64.tar.gz",
        "WasmEdge-plugin-wasi_nn-ggml-0.15.0-darwin_x86_64.tar.gz",
        "WasmEdge-plugin-wasi_nn-ggml-0.15.0-manylinux_2_28_aarch64.tar.gz",
        "WasmEdge-plugin-wasi_nn-ggml-0.15.0-manylinux_2_28_x86_64.tar.gz",
        "WasmEdge-plugin-wasi_nn-ggml-0.15.0-ubuntu20.04_aarch64.tar.gz",
        "WasmEdge-plugin-wasi_nn-ggml-0.15.0-ubuntu20.04_x86_64.tar.gz",
        "WasmEdge-plugin-wasi_nn-ggml-0.15.0-windows_x86_64.zip",
    ];
    let client = WasmEdgeApiClient::default();
    let runtime = Version::new(0, 15, 0);
    let platform = runtime_platform(&client, &runtime).await;
    let archive = plugin_archive_name(
        "wasi_nn-ggml",
        &runtime.to_string(),
        &platform,
        matches!(TargetOS::default(), TargetOS::Windows),
    );
    assert!(archives.contains(&archive.as_str()), "missing {archive}");
}

#[tokio::test]
#[ignore = "requires live GitHub Releases API access"]
async fn test_github_assets_list_contains_expected_platform() {
    let runtime = system::toolchain::get_installed_wasmedge_version()
        .and_then(|tag| Version::parse(&tag).ok())
        .unwrap_or_else(|| Version::new(0, 15, 0));
    let client = WasmEdgeApiClient::default();
    let platform = runtime_platform(&client, &runtime).await;
    let assets = client
        .github_release_assets(&runtime.to_string())
        .await
        .expect("release assets");
    assert!(
        assets.iter().any(|asset| asset.platform == platform),
        "no plugins for {platform} in {runtime}"
    );
}
