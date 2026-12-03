use semver::Version;
use serde_json::Value;
use wasmedgeup::system::{self, plugins::plugin_platform_key};

const ASSET_PREFIX: &str = "WasmEdge-plugin-";
const GH_RELEASE_TAG_API: &str = "https://api.github.com/repos/WasmEdge/WasmEdge/releases/tags";

#[tokio::test]
async fn test_github_assets_list_contains_expected_platform() {
    let spec = system::detect();
    let runtime =
        system::toolchain::get_installed_wasmedge_version().unwrap_or_else(|| "0.15.0".to_string());
    let runtime_ver = Version::parse(&runtime).unwrap_or_else(|_| Version::new(0, 15, 0));
    let platform = plugin_platform_key(&spec.os, &runtime_ver).expect("platform key");
    let url = format!("{GH_RELEASE_TAG_API}/{runtime}");

    let client = reqwest::Client::new();
    let resp = client
        .get(&url)
        .header("User-Agent", "wasmedgeup-tests")
        .send()
        .await;

    let resp = match resp {
        Ok(r) if r.status().is_success() => r,
        _ => return,
    };
    let text = resp.text().await.unwrap_or_default();
    let v: Value = match serde_json::from_str(&text) {
        Ok(j) => j,
        Err(_) => return,
    };

    let mut names: Vec<String> = Vec::new();
    if let Some(arr) = v.get("assets").and_then(|a| a.as_array()) {
        for a in arr {
            if let Some(name) = a.get("name").and_then(|s| s.as_str()) {
                if name.starts_with(ASSET_PREFIX) {
                    names.push(name.to_string());
                }
            }
        }
    }

    let matched = names.iter().any(|n| n.contains(&platform));
    assert!(
        matched || names.is_empty(),
        "Either matched a platform asset, or release has no plugin assets at all"
    );
}
