use semver::Version;
use wasmedgeup::api::WasmEdgeApiClient;
use wasmedgeup::system::{self, plugins::plugin_platform_key};

#[tokio::test]
async fn test_github_assets_list_contains_expected_platform() {
    let spec = system::detect();
    let runtime = system::toolchain::get_installed_wasmedge_version()
        .and_then(|tag| Version::parse(&tag).ok())
        .unwrap_or_else(|| Version::new(0, 15, 0));
    let client = WasmEdgeApiClient::default();
    let asset = client
        .runtime_asset(&runtime, None, spec.os.arch)
        .await
        .expect("runtime asset");
    let platform = match asset.linux_platform {
        Some(platform) => platform.key().to_owned(),
        None => plugin_platform_key(&spec.os, &runtime).expect("platform key"),
    };
    let assets = client
        .github_release_assets(&runtime.to_string())
        .await
        .expect("release assets");
    assert!(
        assets.is_empty() || assets.iter().any(|asset| asset.platform == platform),
        "no plugins for {platform} in {runtime}"
    );
}
