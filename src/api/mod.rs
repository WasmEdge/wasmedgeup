use std::{
    fmt::Write,
    io::{Read, Seek},
    path::Path,
    sync::{Mutex, PoisonError},
};

use crate::{
    constants::{
        CHECKSUM_FILE_NAME, DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_REQUEST_TIMEOUT_SECS,
        DOWNLOAD_BUFFER_SIZE, WASMEDGE_GH_RELEASE_TAG_API, WASMEDGE_GIT_URL,
        WASMEDGE_RELEASE_BASE_URL,
    },
    http::HttpClientConfig,
    prelude::*,
    target::{linux::LinuxPlatform, TargetArch, TargetOS},
};
pub mod releases;
use indicatif::{ProgressBar, ProgressState, ProgressStyle};
pub use releases::ReleasesFilter;

use reqwest::{Client, Response};
use semver::Version;
use sha2::{Digest, Sha256};
use snafu::ResultExt;
use tempfile::NamedTempFile;
use tokio::{
    fs::{File, OpenOptions},
    io::AsyncWriteExt,
};
use url::Url;

#[derive(Debug, Clone)]
pub struct WasmEdgeApiClient {
    /// Connection timeout in seconds
    pub connect_timeout: u64,
    /// Request timeout in seconds
    pub request_timeout: u64,
}

/// The most recently built HTTP client together with the timeouts it was
/// built from. A wasmedgeup process uses one timeout configuration, so a
/// single slot lets every request share one connection pool instead of paying
/// a new TCP + TLS handshake each time, while keeping the cache bounded; a
/// different configuration simply replaces it.
static HTTP_CLIENT: Mutex<Option<((u64, u64), Client)>> = Mutex::new(None);

enum Probe {
    Checksum,
    Archive,
}

/// Maximum response body accepted by the release publication GET fallback.
const MAX_PUBLICATION_PROBE_BODY_BYTES: u64 = 1024 * 1024;

/// Maximum number of release tags checked for published assets per operation.
const MAX_RELEASE_PUBLICATION_PROBES: usize = 10;

/// Return the client in `slot` if it was built with `timeouts`; otherwise
/// `build` one, store it in `slot` and return it.
fn cached_http_client(
    slot: &mut Option<((u64, u64), Client)>,
    timeouts: (u64, u64),
    build: impl FnOnce() -> Result<Client>,
) -> Result<Client> {
    if let Some((_, client)) = slot.as_ref().filter(|(cached, _)| *cached == timeouts) {
        return Ok(client.clone());
    }

    let client = build()?;
    *slot = Some((timeouts, client.clone()));
    Ok(client)
}

impl WasmEdgeApiClient {
    fn http_client(&self) -> Result<Client> {
        // The slot only ever holds a finished client, so a poisoned lock is still safe to reuse.
        let mut slot = HTTP_CLIENT.lock().unwrap_or_else(PoisonError::into_inner);
        cached_http_client(
            &mut slot,
            (self.connect_timeout, self.request_timeout),
            || {
                HttpClientConfig::new()
                    .with_connect_timeout(self.connect_timeout)
                    .with_request_timeout(self.request_timeout)
                    .build()
            },
        )
    }

    /// Fetch the first `num_releases` published WasmEdge versions from the upstream git
    /// remote.
    pub async fn releases(
        &self,
        filter: ReleasesFilter,
        num_releases: usize,
    ) -> Result<Vec<Version>> {
        let candidates = fetch_releases_blocking(filter).await?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.http_client()?;
        let candidates = candidates
            .into_iter()
            .map(|version| {
                let url = Self::checksum_url(&version.to_string());
                (version, url)
            })
            .collect();
        Self::filter_published(&client, candidates, num_releases).await
    }

    pub(crate) async fn releases_with_latest(
        &self,
        filter: ReleasesFilter,
        num_releases: usize,
    ) -> Result<(Vec<Version>, Version)> {
        let candidates = fetch_releases_blocking(ReleasesFilter::All).await?;
        if candidates.is_empty() {
            return Err(Error::NoReleasesFound);
        }
        let client = self.http_client()?;
        let candidates = candidates
            .into_iter()
            .map(|version| {
                let url = Self::checksum_url(&version.to_string());
                (version, url)
            })
            .collect();
        Self::published_releases_with_latest(&client, candidates, filter, num_releases).await
    }

    /// Return the newest stable version whose release assets are uploaded.
    ///
    /// A tag can exist before its GitHub Release has assets. Walk the stable
    /// tags newest-first and return the first whose SHA256SUM is reachable on
    /// the release CDN. The CDN is probed instead of the Releases REST API
    /// because the API is rate-limited for unauthenticated callers.
    pub async fn latest_release(&self) -> Result<Version> {
        let candidates = fetch_releases_blocking(ReleasesFilter::Stable).await?;
        self.latest_release_from_candidates(candidates).await
    }

    async fn latest_release_from_candidates(&self, candidates: Vec<Version>) -> Result<Version> {
        if candidates.is_empty() {
            return Err(Error::NoReleasesFound);
        }
        let client = self.http_client()?;
        let candidates = candidates
            .into_iter()
            .map(|version| {
                let url = Self::checksum_url(&version.to_string());
                (version, url)
            })
            .collect();
        Self::first_published(&client, candidates).await
    }

    /// Return the first version whose checksum `Url` is downloadable.
    async fn first_published(client: &Client, candidates: Vec<(Version, Url)>) -> Result<Version> {
        for (version, url) in candidates.into_iter().take(MAX_RELEASE_PUBLICATION_PROBES) {
            if Self::is_release_published(client, url).await? {
                return Ok(version);
            }
            tracing::debug!(%version, "stable tag has no published assets yet — skipping");
        }
        Err(Error::NoPublishedReleasesFound)
    }

    /// Filter candidate releases, returning up to `num_releases` published versions
    /// matching `filter` together with the newest published stable release.
    ///
    /// Candidates are probed newest-first via their SHA256SUM file on the release CDN.
    /// Tags that return 404/410 (draft or unpublished releases) are skipped.
    pub(crate) async fn published_releases_with_latest(
        client: &Client,
        candidates: Vec<(Version, Url)>,
        filter: ReleasesFilter,
        num_releases: usize,
    ) -> Result<(Vec<Version>, Version)> {
        if candidates.is_empty() {
            return Err(Error::NoReleasesFound);
        }

        let mut releases = Vec::with_capacity(num_releases);
        let mut latest_stable = None;
        let mut consecutive_unpublished = 0;

        for (version, url) in candidates {
            let matches_filter = filter.matches(&version);
            let is_stable = ReleasesFilter::Stable.matches(&version);

            let need_filter_release = matches_filter && releases.len() < num_releases;
            let need_latest = is_stable && latest_stable.is_none();

            if !need_filter_release && !need_latest {
                if releases.len() >= num_releases && latest_stable.is_some() {
                    break;
                }
                continue;
            }

            if Self::is_release_published(client, url).await? {
                consecutive_unpublished = 0;
                if need_filter_release {
                    releases.push(version.clone());
                }
                if need_latest {
                    latest_stable = Some(version);
                }
            } else {
                tracing::debug!(%version, "release tag has no published assets yet — skipping");
                consecutive_unpublished += 1;
                if consecutive_unpublished >= MAX_RELEASE_PUBLICATION_PROBES {
                    break;
                }
            }

            if releases.len() >= num_releases && latest_stable.is_some() {
                break;
            }
        }

        let latest = latest_stable.ok_or(Error::NoPublishedReleasesFound)?;
        Ok((releases, latest))
    }

    /// Filter candidate releases, returning up to `num_releases` published versions.
    pub(crate) async fn filter_published(
        client: &Client,
        candidates: Vec<(Version, Url)>,
        num_releases: usize,
    ) -> Result<Vec<Version>> {
        let mut releases = Vec::with_capacity(num_releases);
        let mut consecutive_unpublished = 0;

        for (version, url) in candidates {
            if releases.len() >= num_releases {
                break;
            }
            if Self::is_release_published(client, url).await? {
                consecutive_unpublished = 0;
                releases.push(version);
            } else {
                tracing::debug!(%version, "release tag has no published assets yet — skipping");
                consecutive_unpublished += 1;
                if consecutive_unpublished >= MAX_RELEASE_PUBLICATION_PROBES {
                    break;
                }
            }
        }

        Ok(releases)
    }

    /// Return `true` if the file at `url` is downloadable.
    ///
    /// HEAD first; retry as GET when HEAD is rejected or fails at transport.
    /// 404/410 means the file is not published. Other GET errors propagate.
    async fn is_release_published(client: &Client, url: Url) -> Result<bool> {
        Self::probe(client, url, Probe::Checksum).await
    }

    async fn probe(client: &Client, url: Url, kind: Probe) -> Result<bool> {
        match client.head(url.clone()).send().await {
            Ok(head) if is_missing_status(head.status()) => return Ok(false),
            Ok(head) if head.status().is_success() => return Ok(true),
            Ok(head) => tracing::debug!(
                status = %head.status(),
                %url,
                "HEAD was rejected; retrying as GET",
            ),
            Err(e) => tracing::debug!(
                error = %e,
                %url,
                "HEAD failed at transport; retrying as GET",
            ),
        }

        let mut request = client.get(url);
        if matches!(kind, Probe::Archive) {
            // The real download verifies the archive. A probe needs only its status.
            request = request.header(reqwest::header::RANGE, "bytes=0-0");
        }
        let get = request.send().await.context(RequestSnafu {
            resource: "release publication check",
        })?;
        if is_missing_status(get.status()) {
            return Ok(false);
        }
        let get = get.error_for_status().context(RequestSnafu {
            resource: "release publication check",
        })?;
        if matches!(kind, Probe::Checksum) {
            Self::consume_publication_probe_body(get).await?;
        }
        Ok(true)
    }

    /// Consume a successful GET probe without buffering its full body.
    ///
    /// Checking `Content-Length` rejects known oversized responses before any
    /// body read. The byte counter also enforces the limit for chunked or
    /// otherwise lengthless responses while retaining the existing guarantee
    /// that truncated response bodies are reported as request errors.
    async fn consume_publication_probe_body(mut response: Response) -> Result<()> {
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PUBLICATION_PROBE_BODY_BYTES)
        {
            return Err(Self::publication_probe_body_too_large());
        }

        let mut bytes_read = 0_u64;
        while let Some(chunk) = response.chunk().await.context(RequestSnafu {
            resource: "release publication check",
        })? {
            bytes_read = bytes_read.saturating_add(chunk.len() as u64);
            if bytes_read > MAX_PUBLICATION_PROBE_BODY_BYTES {
                return Err(Self::publication_probe_body_too_large());
            }
        }
        Ok(())
    }

    fn publication_probe_body_too_large() -> Error {
        Error::IO {
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "release publication check response exceeds the {}-byte limit",
                    MAX_PUBLICATION_PROBE_BODY_BYTES
                ),
            ),
        }
    }

    /// Build the URL of the SHA256SUM file for release `tag`.
    fn checksum_url(tag: &str) -> Url {
        let mut url = Url::parse(WASMEDGE_RELEASE_BASE_URL)
            .expect("WASMEDGE_RELEASE_BASE_URL must be a valid URL");
        url.path_segments_mut()
            .expect("base is valid URL")
            .extend(&[tag, CHECKSUM_FILE_NAME]);
        url
    }

    /// Parse `version` as semver, or resolve `"latest"` via `latest_release`.
    pub async fn resolve_version(&self, version: &str) -> Result<Version> {
        if version == "latest" {
            self.latest_release().await
        } else {
            Version::parse(version).context(SemVerSnafu {})
        }
    }

    pub async fn download_asset(
        &self,
        asset: &Asset,
        tmpdir: impl AsRef<Path>,
        no_progress: bool,
    ) -> Result<NamedTempFile> {
        let url = asset.url()?;
        tracing::debug!(%url, "Starting download for asset");

        let client = self.http_client()?;
        let response = client
            .get(url)
            .send()
            .await
            .context(RequestSnafu {
                resource: "asset download",
            })?
            .error_for_status()
            .context(RequestSnafu {
                resource: "asset download",
            })?;

        let named = NamedTempFile::new_in(tmpdir)?;
        let mut async_file = OpenOptions::new().write(true).open(named.path()).await?;

        stream_response_to_file(no_progress, response, &mut async_file).await?;
        drop(async_file);

        Ok(named)
    }

    /// Fetch the SHA256 checksum for `archive_name` from the SHA256SUM file
    /// published alongside release `tag`.
    ///
    /// The WasmEdge release process publishes a single SHA256SUM file per
    /// release tag that lists hashes for both runtime archives and plugin
    /// archives, so the same lookup serves both installer paths.
    pub async fn get_archive_checksum(&self, tag: &str, archive_name: &str) -> Result<String> {
        self.release_checksums(tag).await?.get(archive_name)
    }

    pub(crate) async fn release_checksums(&self, tag: &str) -> Result<Checksums> {
        let response = self
            .http_client()?
            .get(Self::checksum_url(tag))
            .send()
            .await
            .context(RequestSnafu {
                resource: "checksums",
            })?;
        if is_missing_status(response.status()) {
            return Err(Error::ChecksumNotFound {
                version: tag.to_owned(),
                asset: CHECKSUM_FILE_NAME.into(),
            });
        }
        let content = response
            .error_for_status()
            .context(RequestSnafu {
                resource: "checksums",
            })?
            .text()
            .await
            .context(RequestSnafu {
                resource: "checksums",
            })?;
        Ok(Checksums::new(tag, content))
    }

    /// Thin wrapper over [`get_archive_checksum`] for callers that already
    /// hold an [`Asset`] value (runtime installer path).
    pub async fn get_release_checksum(&self, version: &Version, asset: &Asset) -> Result<String> {
        self.get_archive_checksum(&version.to_string(), &asset.archive_name)
            .await
    }

    pub async fn verify_file_checksum(file: &mut std::fs::File, expected: &str) -> Result<()> {
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; DOWNLOAD_BUFFER_SIZE];

        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }

        let actual = hex::encode(hasher.finalize());
        if actual != expected {
            return Err(Error::ChecksumMismatch {
                expected: expected.to_string(),
                actual,
            });
        }

        file.rewind()?;
        Ok(())
    }

    /// Download `url` to the file at `to`, streaming chunks and optionally
    /// showing a progress bar. The target file is created or truncated; its
    /// parent directory must already exist.
    ///
    /// `resource` is the label used in any [`Error::Request`] surfaced from
    /// this call — pass something descriptive of *what* the caller is
    /// downloading (e.g. `"plugin download"`) so user-facing errors stay
    /// specific instead of collapsing every download into a generic label.
    pub async fn download_to_path(
        &self,
        url: Url,
        to: &Path,
        no_progress: bool,
        resource: &'static str,
    ) -> Result<()> {
        tracing::debug!(%url, target = %to.display(), %resource, "Starting download to path");

        let client = self.http_client()?;
        let response = client
            .get(url)
            .send()
            .await
            .context(RequestSnafu { resource })?
            .error_for_status()
            .context(RequestSnafu { resource })?;

        let mut async_file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(to)
            .await?;
        stream_response_to_file(no_progress, response, &mut async_file).await?;
        Ok(())
    }

    /// Fetch plugin asset metadata from the GitHub Releases API for `tag`.
    ///
    /// A 404 (tag doesn't exist or has no published assets) yields an empty
    /// Vec rather than an error — callers treat "no assets" and "tag not
    /// found" the same way. Other non-2xx statuses (403 rate-limit, 5xx
    /// outage, etc.) and JSON parse failures are surfaced as typed errors.
    pub async fn github_release_assets(&self, tag: &str) -> Result<Vec<PluginAssetInfo>> {
        let files = self.github_release_files(tag).await?;
        Ok(plugin_assets(&files, tag))
    }

    pub(crate) async fn github_release_files(&self, tag: &str) -> Result<Vec<String>> {
        let url = format!("{WASMEDGE_GH_RELEASE_TAG_API}/{tag}");
        let client = self.http_client()?;
        let resp = client.get(&url).send().await.context(RequestSnafu {
            resource: "release metadata",
        })?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            tracing::debug!(tag, "release metadata 404 — tag has no published assets");
            return Ok(Vec::new());
        }
        let resp = resp.error_for_status().context(RequestSnafu {
            resource: "release metadata",
        })?;
        let text = resp.text().await.context(RequestSnafu {
            resource: "release metadata body",
        })?;
        let v: serde_json::Value = serde_json::from_str(&text).context(JsonSnafu {
            resource: "release metadata",
        })?;
        Ok(v["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|asset| asset["name"].as_str().map(str::to_owned))
            .collect())
    }

    /// Resolve a fresh install, consulting live release metadata only for Linux
    /// versions outside the bundled inventory.
    pub async fn runtime_asset(
        &self,
        version: &Version,
        requested_os: Option<TargetOS>,
        arch: TargetArch,
    ) -> Result<Asset> {
        let os = requested_os.unwrap_or_default();
        let explicit = requested_os.is_some();
        if !matches!(os, TargetOS::Linux | TargetOS::Ubuntu)
            || LinuxPlatform::history(version).is_some()
        {
            return Asset::resolve(version, os, arch, explicit, &[]);
        }
        let files = self.github_release_files(&version.to_string()).await;
        self.live_runtime_asset(version, os, arch, explicit, files, Asset::url)
            .await
    }

    async fn live_runtime_asset(
        &self,
        version: &Version,
        os: TargetOS,
        arch: TargetArch,
        explicit: bool,
        metadata: Result<Vec<String>>,
        url: impl Fn(&Asset) -> Result<Url>,
    ) -> Result<Asset> {
        match metadata {
            Ok(files) => return Asset::resolve(version, os, arch, explicit, &files),
            Err(Error::Request { source, .. })
                if matches!(
                    source.status(),
                    Some(reqwest::StatusCode::FORBIDDEN | reqwest::StatusCode::TOO_MANY_REQUESTS)
                ) =>
            {
                tracing::debug!(%version, "Release metadata unavailable, probing the CDN")
            }
            Err(error) => return Err(error),
        }

        let client = self.http_client()?;
        for platform in LinuxPlatform::candidates(os, arch, explicit) {
            let asset = Asset::linux(version, platform);
            if Self::probe(&client, url(&asset)?, Probe::Archive).await? {
                return Ok(asset);
            }
        }
        Err(Error::RuntimeNotPublished {
            version: version.to_string(),
            os: format!("{os:?}"),
            arch: format!("{arch:?}"),
        })
    }

    /// Returns `true` if `url` responds with a successful status to HEAD
    /// (or GET, as a fallback for servers that disallow HEAD).
    pub async fn head_ok(&self, url: Url) -> bool {
        let Ok(client) = self.http_client() else {
            return false;
        };
        if let Ok(resp) = client.head(url.clone()).send().await {
            if resp.status().is_success() {
                return true;
            }
        }
        if let Ok(resp) = client.get(url).send().await {
            return resp.status().is_success();
        }
        false
    }
}

impl WasmEdgeApiClient {
    pub fn new() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT_SECS,
            request_timeout: DEFAULT_REQUEST_TIMEOUT_SECS,
        }
    }

    pub fn with_connect_timeout(mut self, timeout: u64) -> Self {
        self.connect_timeout = timeout;
        self
    }

    pub fn with_request_timeout(mut self, timeout: u64) -> Self {
        self.request_timeout = timeout;
        self
    }
}

impl Default for WasmEdgeApiClient {
    fn default() -> Self {
        Self::new()
    }
}

#[tracing::instrument(level = tracing::Level::DEBUG, skip(response, target_file), fields(size = response.content_length()))]
async fn stream_response_to_file(
    no_progress: bool,
    mut response: Response,
    target_file: &mut File,
) -> Result<()> {
    let content_length = response.content_length().unwrap_or(0);

    let pb = if !no_progress && content_length > 0 {
        Some(download_progress_bar(
            response.content_length().unwrap_or_default(),
        ))
    } else {
        None
    };

    while let Some(mut chunk) = response
        .chunk()
        .await
        .context(RequestSnafu { resource: "chunk" })?
    {
        if let Some(ref pb) = pb {
            pb.inc(chunk.len() as u64)
        }
        target_file.write_buf(&mut chunk).await?;
    }

    target_file.flush().await?;

    if let Some(ref pb) = pb {
        pb.finish_and_clear();
    }

    Ok(())
}

pub(crate) struct Checksums {
    tag: String,
    content: String,
}

impl Checksums {
    pub(crate) fn new(tag: &str, content: String) -> Self {
        Self {
            tag: tag.into(),
            content,
        }
    }

    pub(crate) fn get(&self, archive: &str) -> Result<String> {
        for line in self.content.lines() {
            let mut fields = line.split_whitespace();
            if let (Some(hash), Some(name), None) = (fields.next(), fields.next(), fields.next()) {
                if name == archive
                    && hash.len() == 64
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Ok(hash.to_ascii_lowercase());
                }
            }
        }
        Err(Error::ChecksumNotFound {
            version: self.tag.clone(),
            asset: archive.into(),
        })
    }
}

pub(crate) fn plugin_assets(files: &[String], tag: &str) -> Vec<PluginAssetInfo> {
    files
        .iter()
        .filter_map(|name| {
            let (plugin, version, platform) = parse_plugin_asset_name(name, tag)?;
            Some(PluginAssetInfo {
                plugin,
                version,
                platform,
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct Asset {
    pub version: Version,
    pub archive_name: String,
    pub install_name: String,
    pub linux_platform: Option<LinuxPlatform>,
}

impl Asset {
    pub(crate) fn linux(version: &Version, platform: LinuxPlatform) -> Self {
        Self {
            version: version.clone(),
            archive_name: platform.archive(version),
            install_name: format!("WasmEdge-{version}-Linux"),
            linux_platform: Some(platform),
        }
    }

    fn resolve(
        version: &Version,
        os: TargetOS,
        arch: TargetArch,
        explicit: bool,
        files: &[String],
    ) -> Result<Self> {
        let (system, suffix) = match os {
            TargetOS::Linux | TargetOS::Ubuntu => {
                let platform = LinuxPlatform::resolve(version, os, arch, explicit, files)?;
                return Ok(Self::linux(version, platform));
            }
            TargetOS::Darwin => (
                "Darwin",
                match arch {
                    TargetArch::X86_64 => "darwin_x86_64.tar.gz",
                    TargetArch::Aarch64 => "darwin_arm64.tar.gz",
                },
            ),
            TargetOS::Windows => ("Windows", "windows.zip"),
        };
        Ok(Self {
            version: version.clone(),
            archive_name: format!("WasmEdge-{version}-{suffix}"),
            install_name: format!("WasmEdge-{version}-{system}"),
            linux_platform: None,
        })
    }

    pub fn url(&self) -> Result<Url> {
        let mut url = Url::parse(WASMEDGE_RELEASE_BASE_URL)
            .expect("WASMEDGE_RELEASE_BASE_URL must be a valid URL");

        url.path_segments_mut()
            .expect("base is valid URL")
            .extend(&[&self.version.to_string(), &self.archive_name]);

        Ok(url)
    }
}

fn download_progress_bar(size: u64) -> ProgressBar {
    let pb = ProgressBar::new(size);
    pb.set_style(
        ProgressStyle::with_template(
            "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({eta})",
        )
        .expect("progress bar template is valid")
        .with_key("eta", |state: &ProgressState, w: &mut dyn Write| {
            let _ = write!(w, "{:.1}s", state.eta().as_secs_f64());
        })
        .progress_chars("#>-"),
    );

    pb
}

pub fn latest_installed_version(versions_dir: &Path) -> Result<Option<Version>> {
    if !versions_dir.exists() {
        return Ok(None);
    }

    let mut versions = Vec::new();
    for entry in std::fs::read_dir(versions_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                if let Ok(ver) = Version::parse(name) {
                    versions.push(ver);
                }
            }
        }
    }

    versions.sort_by(|a, b| b.cmp(a));
    Ok(versions.into_iter().next())
}

/// Whether a download failed because the asset is not, or no longer, published.
pub(crate) fn is_missing_asset(error: &Error) -> bool {
    matches!(error, Error::Request { source, .. } if source.status().is_some_and(is_missing_status))
}

/// Return `true` for 404 and 410: the asset is not, or no longer, published.
fn is_missing_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status,
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
    )
}

/// Run the synchronous gix-based release enumeration on a blocking worker.
///
/// `releases::get_all` performs blocking network I/O. Running it on the tokio
/// runtime directly would stall other async tasks for the duration of the git
/// protocol handshake, so we hop to a blocking thread.
async fn fetch_releases_blocking(filter: ReleasesFilter) -> Result<Vec<Version>> {
    match tokio::task::spawn_blocking(move || releases::get_all(WASMEDGE_GIT_URL, filter)).await {
        Ok(inner) => inner,
        Err(join_err) => Err(Error::Io {
            action: "release-enumeration task".to_string(),
            path: WASMEDGE_GIT_URL.to_string(),
            source: crate::error::join_err_to_io_error(join_err),
        }),
    }
}

/// Metadata describing a single plugin release asset as published on
/// GitHub's release API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginAssetInfo {
    pub plugin: String,
    pub version: String,
    pub platform: String,
}

const PLUGIN_ASSET_PREFIX: &str = "WasmEdge-plugin-";
const PLUGIN_TAR_GZ: &str = ".tar.gz";
const PLUGIN_ZIP: &str = ".zip";

/// Parse a plugin archive filename like
/// `WasmEdge-plugin-wasi_nn-ggml-0.15.0-manylinux_2_28_x86_64.tar.gz` into
/// `(plugin, version, platform)`. The `tag` parameter disambiguates where
/// the plugin-name portion ends (since plugin names may themselves contain
/// dashes, e.g. `wasi-logging`).
fn parse_plugin_asset_name(name: &str, tag: &str) -> Option<(String, String, String)> {
    let rest = name.strip_prefix(PLUGIN_ASSET_PREFIX)?;
    let needle = format!("-{tag}-");
    let idx = rest.find(&needle)?;
    let plugin = &rest[..idx];
    let plat_with_ext = &rest[idx + needle.len()..];
    let platform = plat_with_ext
        .strip_suffix(PLUGIN_TAR_GZ)
        .or_else(|| plat_with_ext.strip_suffix(PLUGIN_ZIP))?;
    Some((plugin.to_string(), tag.to_string(), platform.to_string()))
}

/// Build the canonical archive filename for a plugin, e.g.
/// `WasmEdge-plugin-wasi_nn-ggml-0.15.0-manylinux_2_28_x86_64.tar.gz`.
///
/// The returned string matches the entry published in the release-level
/// SHA256SUM file, so it can be used both to compose the download URL
/// (see [`plugin_asset_url`]) and to look up the expected checksum via
/// [`WasmEdgeApiClient::get_archive_checksum`].
pub fn plugin_archive_name(plugin: &str, runtime: &str, platform: &str, is_zip: bool) -> String {
    let ext = if is_zip { "zip" } else { "tar.gz" };
    format!("{PLUGIN_ASSET_PREFIX}{plugin}-{runtime}-{platform}.{ext}")
}

/// Build the download URL for a plugin archive on GitHub releases.
///
/// Produces `{base}/{runtime}/WasmEdge-plugin-{plugin}-{runtime}-{platform}.{ext}`
/// where `ext` is `.zip` when `is_zip` is `true`, else `.tar.gz`. Callers
/// select the archive format for their target platform.
pub fn plugin_asset_url(plugin: &str, runtime: &str, platform: &str, is_zip: bool) -> Result<Url> {
    let filename = plugin_archive_name(plugin, runtime, platform, is_zip);
    let mut url = Url::parse(WASMEDGE_RELEASE_BASE_URL)
        .expect("WASMEDGE_RELEASE_BASE_URL must be a valid URL");
    url.path_segments_mut()
        .expect("base is valid URL")
        .extend(&[runtime, &filename]);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        io::Write as _,
        net::{TcpListener, TcpStream},
        sync::Arc,
    };

    fn v(s: &str) -> Version {
        Version::parse(s).expect("valid semver")
    }

    fn cached_http_client_timeouts() -> Option<(u64, u64)> {
        HTTP_CLIENT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(timeouts, _)| *timeouts)
    }

    fn counting_build(builds: &Cell<usize>) -> impl FnOnce() -> Result<Client> + '_ {
        move || {
            builds.set(builds.get() + 1);
            Ok(Client::new())
        }
    }

    #[test]
    fn cached_http_client_builds_once_for_same_timeouts() {
        let mut slot = None;
        let builds = Cell::new(0);

        cached_http_client(&mut slot, (1, 2), counting_build(&builds)).expect("first build");
        cached_http_client(&mut slot, (1, 2), counting_build(&builds)).expect("reuse");

        assert_eq!(
            builds.get(),
            1,
            "a second call with the same timeouts must reuse the cached client"
        );
        assert_eq!(slot.as_ref().map(|(timeouts, _)| *timeouts), Some((1, 2)));
    }

    #[test]
    fn cached_http_client_rebuilds_when_timeouts_change() {
        let mut slot = None;
        let builds = Cell::new(0);

        cached_http_client(&mut slot, (1, 2), counting_build(&builds)).expect("build");
        cached_http_client(&mut slot, (1, 3), counting_build(&builds)).expect("rebuild");

        assert_eq!(
            builds.get(),
            2,
            "different timeouts must build a new client"
        );
        assert_eq!(
            slot.as_ref().map(|(timeouts, _)| *timeouts),
            Some((1, 3)),
            "the new client replaces the old one"
        );
    }

    #[test]
    fn cached_http_client_does_not_cache_failed_builds() {
        let mut slot = None;

        let result = cached_http_client(&mut slot, (1, 2), || {
            Err(Error::HttpClientBuild {
                reason: "boom".into(),
            })
        });

        assert!(result.is_err());
        assert!(slot.is_none(), "a failed build must leave the slot empty");
    }

    // The process-wide slot is shared, so tests observing it must not interleave.
    #[test]
    #[serial_test::serial(http_client_cache)]
    fn http_client_stores_the_instance_timeouts_in_the_shared_slot() {
        let api = WasmEdgeApiClient::new()
            .with_connect_timeout(9_001)
            .with_request_timeout(9_002);

        api.http_client().expect("build");

        assert_eq!(cached_http_client_timeouts(), Some((9_001, 9_002)));
    }

    #[test]
    fn assets_follow_the_published_files_for_each_tag() {
        use TargetArch::{Aarch64, X86_64};
        use TargetOS::{Darwin, Linux, Ubuntu, Windows};

        for (tag, os, arch, suffix) in [
            ("0.11.0", Ubuntu, X86_64, "manylinux2014_x86_64.tar.gz"),
            ("0.11.1", Ubuntu, X86_64, "ubuntu20.04_x86_64.tar.gz"),
            ("0.13.5", Ubuntu, Aarch64, "manylinux2014_aarch64.tar.gz"),
            (
                "0.14.0-rc.5",
                Ubuntu,
                Aarch64,
                "manylinux2014_aarch64.tar.gz",
            ),
            ("0.14.0", Linux, X86_64, "manylinux2014_x86_64.tar.gz"),
            (
                "0.14.1-beta.1",
                Linux,
                Aarch64,
                "manylinux_2_28_aarch64.tar.gz",
            ),
            ("0.14.1", Linux, Aarch64, "manylinux2014_aarch64.tar.gz"),
            (
                "0.15.0-alpha.1",
                Linux,
                X86_64,
                "manylinux_2_28_x86_64.tar.gz",
            ),
            ("0.18.1", Ubuntu, Aarch64, "manylinux_2_28_aarch64.tar.gz"),
            ("0.18.1", Ubuntu, X86_64, "ubuntu20.04_x86_64.tar.gz"),
            ("0.15.0", Darwin, Aarch64, "darwin_arm64.tar.gz"),
            ("0.15.0", Darwin, X86_64, "darwin_x86_64.tar.gz"),
            ("0.15.0", Windows, X86_64, "windows.zip"),
        ] {
            let asset = Asset::resolve(&v(tag), os, arch, false, &[]).unwrap();
            assert_eq!(asset.archive_name, format!("WasmEdge-{tag}-{suffix}"));
            let system = if os == Ubuntu { Linux } else { os };
            assert_eq!(asset.install_name, format!("WasmEdge-{tag}-{system:?}"));
        }
    }

    #[test]
    fn explicit_os_requires_that_build_family() {
        let asset = |tag, os, arch| Asset::resolve(&v(tag), os, arch, true, &[]);
        assert!(asset("0.14.0-rc.5", TargetOS::Ubuntu, TargetArch::Aarch64).is_err());
        let ubuntu = asset("0.18.1", TargetOS::Ubuntu, TargetArch::Aarch64).unwrap();
        assert_eq!(
            ubuntu.archive_name,
            "WasmEdge-0.18.1-ubuntu20.04_aarch64.tar.gz"
        );
        let linux = asset("0.18.1", TargetOS::Linux, TargetArch::X86_64).unwrap();
        assert_eq!(
            linux.archive_name,
            "WasmEdge-0.18.1-manylinux_2_28_x86_64.tar.gz"
        );
    }

    #[test]
    fn checksum_must_be_valid_and_match_the_entire_filename() {
        let digest = "AB".repeat(32);
        let sums = Checksums {
            tag: "0.18.1".into(),
            content: format!(
                "{digest}  good.tar.gz\nshort  bad.tar.gz\n{digest}  other.tar.gz extra\n"
            ),
        };
        assert_eq!(
            sums.get("good.tar.gz").unwrap(),
            digest.to_ascii_lowercase()
        );
        for file in ["ood.tar.gz", "bad.tar.gz", "other.tar.gz", "missing"] {
            assert!(matches!(
                sums.get(file),
                Err(Error::ChecksumNotFound { .. })
            ));
        }
    }

    #[test]
    fn unknown_tag_uses_exact_release_files() {
        let version = v("9.0.0-rc.1");
        let mut files = vec!["WasmEdge-9.0.0-ubuntu20.04_x86_64.tar.gz".to_string()];
        let resolve = |files: &[String], explicit| {
            Asset::resolve(
                &version,
                TargetOS::Ubuntu,
                TargetArch::X86_64,
                explicit,
                files,
            )
        };
        assert!(resolve(&files, false).is_err());
        files.push("WasmEdge-9.0.0-rc.1-manylinux_2_28_x86_64.tar.gz".to_string());
        assert_eq!(resolve(&files, false).unwrap().archive_name, files[1]);
        assert!(resolve(&files, true).is_err());
    }

    #[test]
    fn asset_url_is_valid() {
        let a = Asset::resolve(
            &v("0.15.0"),
            TargetOS::Linux,
            TargetArch::X86_64,
            false,
            &[],
        )
        .unwrap();
        let url = a.url().expect("url builds");
        assert_eq!(
            url.as_str(),
            "https://github.com/WasmEdge/WasmEdge/releases/download/0.15.0/WasmEdge-0.15.0-manylinux_2_28_x86_64.tar.gz"
        );
    }

    #[test]
    fn latest_installed_version_missing_dir_is_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("nope");
        assert_eq!(latest_installed_version(&missing).unwrap(), None);
    }

    #[test]
    fn latest_installed_version_empty_dir_is_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(latest_installed_version(tmp.path()).unwrap(), None);
    }

    #[test]
    fn latest_installed_version_picks_highest_semver() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for name in ["0.14.1", "0.15.0", "0.13.5", "not-a-version"] {
            std::fs::create_dir(tmp.path().join(name)).expect("mkdir");
        }
        // Also drop a regular file to ensure it's ignored.
        std::fs::write(tmp.path().join("stray.txt"), "").expect("file");

        let picked = latest_installed_version(tmp.path()).unwrap();
        assert_eq!(picked, Some(v("0.15.0")));
    }

    #[test]
    fn parse_plugin_asset_name_targz() {
        let parsed = parse_plugin_asset_name(
            "WasmEdge-plugin-wasi_nn-ggml-0.15.0-manylinux_2_28_x86_64.tar.gz",
            "0.15.0",
        );
        assert_eq!(
            parsed,
            Some((
                "wasi_nn-ggml".to_string(),
                "0.15.0".to_string(),
                "manylinux_2_28_x86_64".to_string(),
            ))
        );
    }

    #[test]
    fn parse_plugin_asset_name_zip() {
        let parsed = parse_plugin_asset_name(
            "WasmEdge-plugin-wasi_crypto-0.14.1-windows_x86_64.zip",
            "0.14.1",
        );
        assert_eq!(
            parsed,
            Some((
                "wasi_crypto".to_string(),
                "0.14.1".to_string(),
                "windows_x86_64".to_string(),
            ))
        );
    }

    #[test]
    fn parse_plugin_asset_name_rejects_unrelated_prefix() {
        assert_eq!(
            parse_plugin_asset_name("WasmEdge-0.15.0-linux.tar.gz", "0.15.0"),
            None
        );
    }

    #[test]
    fn parse_plugin_asset_name_rejects_tag_mismatch() {
        // The needle "-0.15.0-" is not present in an archive tagged 0.14.1.
        assert_eq!(
            parse_plugin_asset_name(
                "WasmEdge-plugin-wasi_nn-ggml-0.14.1-manylinux2014_x86_64.tar.gz",
                "0.15.0"
            ),
            None
        );
    }

    #[test]
    fn parse_plugin_asset_name_handles_dashed_plugin_names() {
        let parsed = parse_plugin_asset_name(
            "WasmEdge-plugin-wasi-logging-0.15.0-darwin_arm64.tar.gz",
            "0.15.0",
        );
        assert_eq!(
            parsed,
            Some((
                "wasi-logging".to_string(),
                "0.15.0".to_string(),
                "darwin_arm64".to_string(),
            ))
        );
    }

    #[test]
    fn plugin_asset_url_targz() {
        let url = plugin_asset_url("wasi_nn-ggml", "0.15.0", "manylinux_2_28_x86_64", false)
            .expect("url builds");
        assert_eq!(
            url.as_str(),
            "https://github.com/WasmEdge/WasmEdge/releases/download/0.15.0/WasmEdge-plugin-wasi_nn-ggml-0.15.0-manylinux_2_28_x86_64.tar.gz"
        );
    }

    #[test]
    fn plugin_asset_url_zip() {
        let url =
            plugin_asset_url("wasi_crypto", "0.14.1", "windows_x86_64", true).expect("url builds");
        assert_eq!(
            url.as_str(),
            "https://github.com/WasmEdge/WasmEdge/releases/download/0.14.1/WasmEdge-plugin-wasi_crypto-0.14.1-windows_x86_64.zip"
        );
    }

    /// Local HTTP server. Path scheme: `/<head>/<get>/SHA256SUM`, where each
    /// segment is a status code or a named response scenario such as `drop`,
    /// `truncate`, `oversize`, or `chunked-oversize`.
    struct StubServer {
        base: String,
        requests: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl StubServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let base = format!("http://{}", listener.local_addr().expect("addr"));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&requests);
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let log = Arc::clone(&log);
                    std::thread::spawn(move || Self::serve(stream, &log));
                }
            });
            Self { base, requests }
        }

        fn serve(mut stream: TcpStream, log: &Mutex<Vec<(String, String)>>) {
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut buf).expect("read");
                if n == 0 {
                    return;
                }
                head.extend_from_slice(&buf[..n]);
            }
            let request_line = std::str::from_utf8(&head)
                .expect("utf8")
                .lines()
                .next()
                .unwrap();
            let mut parts = request_line.split(' ');
            let method = parts.next().unwrap().to_string();
            let path = parts.next().unwrap().to_string();
            log.lock().unwrap().push((method.clone(), path.clone()));

            let mut segments = path.trim_start_matches('/').split('/');
            let head_action = segments.next().unwrap();
            let get_action = segments.next().unwrap();
            let action = if method == "HEAD" {
                head_action
            } else {
                get_action
            };
            let body = if method == "HEAD" {
                ""
            } else {
                "checksum body"
            };
            if matches!(action, "oversize" | "chunked-oversize") {
                let body_len = MAX_PUBLICATION_PROBE_BODY_BYTES + 1;
                let header = if action == "oversize" {
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                if stream.write_all(header.as_bytes()).is_err() {
                    return;
                }

                let chunk = [b'x'; DOWNLOAD_BUFFER_SIZE];
                let mut remaining = body_len;
                while remaining > 0 {
                    let len = remaining.min(chunk.len() as u64) as usize;
                    let result = if action == "oversize" {
                        stream.write_all(&chunk[..len])
                    } else {
                        write!(stream, "{len:x}\r\n")
                            .and_then(|()| stream.write_all(&chunk[..len]))
                            .and_then(|()| stream.write_all(b"\r\n"))
                    };
                    if result.is_err() {
                        return;
                    }
                    remaining -= len as u64;
                }
                if action == "chunked-oversize" {
                    let _ = stream.write_all(b"0\r\n\r\n");
                }
                return;
            }
            let response = match action {
                "drop" => return,
                "truncate" => {
                    "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\nabc"
                        .to_string()
                }
                code => format!(
                    "HTTP/1.1 {code} Stub\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ),
            };
            let _ = stream.write_all(response.as_bytes());
        }

        fn url(&self, path: &str) -> Url {
            Url::parse(&format!("{}{path}", self.base)).expect("valid url")
        }

        fn methods(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|(method, _)| method.clone())
                .collect()
        }

        fn paths(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|(_, path)| path.clone())
                .collect()
        }
    }

    async fn metadata_failure(server: &StubServer, status: u16) -> Result<Vec<String>> {
        Client::new()
            .get(server.url(&format!("/200/{status}/metadata")))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .context(RequestSnafu {
                resource: "release metadata",
            })?;
        unreachable!("expected a failing metadata response")
    }

    #[tokio::test]
    async fn rate_limited_metadata_uses_the_same_build_preferences_on_the_cdn() {
        let server = StubServer::start();
        let client = WasmEdgeApiClient::default();
        let version = v("0.18.2-rc.2");
        let resolve = |explicit, metadata| {
            client.live_runtime_asset(
                &version,
                TargetOS::Ubuntu,
                TargetArch::X86_64,
                explicit,
                metadata,
                |asset| {
                    let status = if asset.archive_name.contains("ubuntu") {
                        "404/500"
                    } else {
                        "405/oversize"
                    };
                    Ok(server.url(&format!("/{status}/{}", asset.archive_name)))
                },
            )
        };
        let asset = resolve(false, metadata_failure(&server, 429).await)
            .await
            .unwrap();
        assert_eq!(
            asset.archive_name,
            "WasmEdge-0.18.2-rc.2-manylinux2014_x86_64.tar.gz"
        );
        assert_eq!(server.methods(), ["GET", "HEAD", "HEAD", "GET"]);
        assert!(server.paths()[1].ends_with("ubuntu20.04_x86_64.tar.gz"));
        assert!(matches!(
            resolve(true, metadata_failure(&server, 403).await).await,
            Err(Error::RuntimeNotPublished { .. })
        ));
        assert_eq!(&server.methods()[4..], ["GET", "HEAD"]);
    }

    #[tokio::test]
    async fn operational_errors_do_not_change_the_selected_build() {
        for status in [500, 429] {
            let server = StubServer::start();
            let metadata = metadata_failure(&server, status).await;
            let result = WasmEdgeApiClient::default()
                .live_runtime_asset(
                    &v("9.0.0"),
                    TargetOS::Ubuntu,
                    TargetArch::X86_64,
                    false,
                    metadata,
                    |_| Ok(server.url("/500/503/archive")),
                )
                .await;
            assert!(matches!(result, Err(Error::Request { .. })));
            assert_eq!(server.methods().len(), if status == 500 { 1 } else { 3 });
        }
    }

    #[tokio::test]
    async fn missing_asset_downloads_are_recognized() {
        let server = StubServer::start();
        let dir = tempfile::tempdir().unwrap();
        let client = WasmEdgeApiClient::default();
        for (action, missing) in [
            ("404", true),
            ("410", true),
            ("500", false),
            ("drop", false),
        ] {
            let error = client
                .download_to_path(
                    server.url(&format!("/200/{action}/plugin.tar.gz")),
                    &dir.path().join("plugin.tar.gz"),
                    true,
                    "plugin download",
                )
                .await
                .expect_err("download fails");
            assert_eq!(is_missing_asset(&error), missing, "GET {action}");
        }
    }

    #[tokio::test]
    async fn is_release_published_head_success_is_published() {
        let server = StubServer::start();
        let published = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/200/500/SHA256SUM"),
        )
        .await
        .expect("probe succeeds");
        assert!(published);
        assert_eq!(server.methods(), ["HEAD"]);
    }

    #[tokio::test]
    async fn is_release_published_head_404_and_410_are_unpublished() {
        for code in ["404", "410"] {
            let server = StubServer::start();
            let published = WasmEdgeApiClient::is_release_published(
                &Client::new(),
                server.url(&format!("/{code}/200/SHA256SUM")),
            )
            .await
            .expect("probe succeeds");
            assert!(!published, "HEAD {code} must mean unpublished");
            assert_eq!(
                server.methods(),
                ["HEAD"],
                "HEAD {code} must not fall back to GET"
            );
        }
    }

    #[tokio::test]
    async fn is_release_published_falls_back_to_get_when_head_is_rejected() {
        let server = StubServer::start();
        let published = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/405/200/SHA256SUM"),
        )
        .await
        .expect("probe succeeds");
        assert!(published);
        assert_eq!(server.methods(), ["HEAD", "GET"]);
    }

    #[tokio::test]
    async fn is_release_published_falls_back_to_get_when_head_transport_fails() {
        let server = StubServer::start();
        let published = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/drop/200/SHA256SUM"),
        )
        .await
        .expect("probe succeeds");
        assert!(published);
        assert_eq!(server.methods(), ["HEAD", "GET"]);
    }

    #[tokio::test]
    async fn is_release_published_get_404_is_unpublished() {
        let server = StubServer::start();
        let published = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/405/404/SHA256SUM"),
        )
        .await
        .expect("probe succeeds");
        assert!(!published);
        assert_eq!(server.methods(), ["HEAD", "GET"]);
    }

    #[tokio::test]
    async fn is_release_published_get_error_propagates() {
        let server = StubServer::start();
        let err = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/405/500/SHA256SUM"),
        )
        .await
        .expect_err("GET 500 must be an error");
        assert!(matches!(err, Error::Request { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn is_release_published_truncated_get_body_is_an_error() {
        let server = StubServer::start();
        let err = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/405/truncate/SHA256SUM"),
        )
        .await
        .expect_err("a body that cannot be read is not downloadable");
        assert!(matches!(err, Error::Request { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn is_release_published_rejects_oversized_get_body() {
        let server = StubServer::start();
        let err = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/405/oversize/SHA256SUM"),
        )
        .await
        .expect_err("a response larger than the publication probe limit must be rejected");
        assert!(
            matches!(
                err,
                Error::IO { ref source }
                    if source.kind() == std::io::ErrorKind::InvalidData
                        && source.to_string().contains("1048576-byte limit")
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn is_release_published_rejects_oversized_chunked_get_body() {
        let server = StubServer::start();
        let err = WasmEdgeApiClient::is_release_published(
            &Client::new(),
            server.url("/405/chunked-oversize/SHA256SUM"),
        )
        .await
        .expect_err("a chunked response larger than the publication probe limit must be rejected");
        assert!(
            matches!(
                err,
                Error::IO { ref source }
                    if source.kind() == std::io::ErrorKind::InvalidData
                        && source.to_string().contains("1048576-byte limit")
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn first_published_skips_unpublished_newer_tags() {
        let server = StubServer::start();
        let candidates = vec![
            (v("0.17.1"), server.url("/404/200/SHA256SUM")),
            (v("0.17.0"), server.url("/200/200/SHA256SUM")),
            (v("0.16.4"), server.url("/200/200/SHA256SUM")),
        ];
        let latest = WasmEdgeApiClient::first_published(&Client::new(), candidates)
            .await
            .expect("an older tag is published");
        assert_eq!(latest, v("0.17.0"));
        assert_eq!(server.paths(), ["/404/200/SHA256SUM", "/200/200/SHA256SUM"]);
    }

    #[tokio::test]
    async fn first_published_errors_when_no_tag_is_published() {
        let server = StubServer::start();
        let candidates = vec![
            (v("0.17.1"), server.url("/404/200/SHA256SUM")),
            (v("0.17.0"), server.url("/410/200/SHA256SUM")),
        ];
        let err = WasmEdgeApiClient::first_published(&Client::new(), candidates)
            .await
            .expect_err("no candidate is published");
        assert!(matches!(err, Error::NoPublishedReleasesFound), "{err:?}");
    }

    #[tokio::test]
    async fn first_published_caps_publication_probes() {
        let server = StubServer::start();
        let candidates = (0..11)
            .rev()
            .map(|patch| (Version::new(1, 0, patch), server.url("/404/200/SHA256SUM")))
            .collect();

        let err = WasmEdgeApiClient::first_published(&Client::new(), candidates)
            .await
            .expect_err("no candidate is published");

        assert!(matches!(err, Error::NoPublishedReleasesFound), "{err:?}");
        assert_eq!(server.paths().len(), 10);
    }

    #[tokio::test]
    async fn first_published_stops_at_probe_errors() {
        let server = StubServer::start();
        let candidates = vec![
            (v("0.17.1"), server.url("/405/500/SHA256SUM")),
            (v("0.17.0"), server.url("/200/200/SHA256SUM")),
        ];
        let err = WasmEdgeApiClient::first_published(&Client::new(), candidates)
            .await
            .expect_err("a probe error must not select an older tag");
        assert!(matches!(err, Error::Request { .. }), "{err:?}");
        assert_eq!(server.paths(), ["/405/500/SHA256SUM", "/405/500/SHA256SUM"]);
    }

    #[tokio::test]
    async fn published_releases_with_latest_skips_unpublished_draft_tags() {
        let server = StubServer::start();
        let candidates = vec![
            (v("0.19.0"), server.url("/404/200/SHA256SUM")),
            (v("0.18.1"), server.url("/200/200/SHA256SUM")),
            (v("0.18.0"), server.url("/200/200/SHA256SUM")),
            (v("0.17.2"), server.url("/200/200/SHA256SUM")),
        ];

        let (releases, latest) = WasmEdgeApiClient::published_releases_with_latest(
            &Client::new(),
            candidates,
            ReleasesFilter::Stable,
            2,
        )
        .await
        .expect("probe succeeds");

        assert_eq!(releases, vec![v("0.18.1"), v("0.18.0")]);
        assert_eq!(latest, v("0.18.1"));
        assert_eq!(
            server.paths(),
            [
                "/404/200/SHA256SUM",
                "/200/200/SHA256SUM",
                "/200/200/SHA256SUM"
            ]
        );
    }

    #[tokio::test]
    async fn published_releases_with_latest_handles_prereleases_and_filters_drafts() {
        let server = StubServer::start();
        let candidates = vec![
            (v("0.19.0-rc.1"), server.url("/404/200/SHA256SUM")),
            (v("0.18.2-rc.1"), server.url("/200/200/SHA256SUM")),
            (v("0.18.1"), server.url("/200/200/SHA256SUM")),
            (v("0.18.0"), server.url("/200/200/SHA256SUM")),
        ];

        let (releases, latest) = WasmEdgeApiClient::published_releases_with_latest(
            &Client::new(),
            candidates,
            ReleasesFilter::All,
            2,
        )
        .await
        .expect("probe succeeds");

        assert_eq!(releases, vec![v("0.18.2-rc.1"), v("0.18.1")]);
        assert_eq!(latest, v("0.18.1"));
    }

    #[tokio::test]
    async fn published_releases_with_latest_stops_at_probe_errors() {
        let server = StubServer::start();
        let candidates = vec![
            (v("0.19.0"), server.url("/405/500/SHA256SUM")),
            (v("0.18.1"), server.url("/200/200/SHA256SUM")),
        ];

        let err = WasmEdgeApiClient::published_releases_with_latest(
            &Client::new(),
            candidates,
            ReleasesFilter::Stable,
            2,
        )
        .await
        .expect_err("probe error must propagate");

        assert!(matches!(err, Error::Request { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn published_releases_with_latest_caps_consecutive_unpublished_probes() {
        let server = StubServer::start();
        let candidates = (0..12)
            .rev()
            .map(|patch| (Version::new(1, 0, patch), server.url("/404/200/SHA256SUM")))
            .collect();

        let err = WasmEdgeApiClient::published_releases_with_latest(
            &Client::new(),
            candidates,
            ReleasesFilter::Stable,
            5,
        )
        .await
        .expect_err("no candidate is published");

        assert!(matches!(err, Error::NoPublishedReleasesFound), "{err:?}");
        assert_eq!(server.paths().len(), 10);
    }

    #[tokio::test]
    async fn filter_published_skips_unpublished_tags() {
        let server = StubServer::start();
        let candidates = vec![
            (v("0.19.0"), server.url("/404/200/SHA256SUM")),
            (v("0.18.1"), server.url("/200/200/SHA256SUM")),
            (v("0.18.0"), server.url("/404/200/SHA256SUM")),
            (v("0.17.2"), server.url("/200/200/SHA256SUM")),
        ];

        let releases = WasmEdgeApiClient::filter_published(&Client::new(), candidates, 2)
            .await
            .expect("probe succeeds");

        assert_eq!(releases, vec![v("0.18.1"), v("0.17.2")]);
    }
}
