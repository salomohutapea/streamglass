//! GitHub update checker for the Rust release channel.

use std::cmp::Ordering;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use hyper::Request;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use regex::Regex;
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::runner::PlatformError;

/// GitHub repository slug queried for release updates.
pub const RELEASE_REPO: &str = "salomohutapea/streamglass";
/// Expected prefix for validated GitHub release HTML URLs.
pub const RELEASES_PREFIX: &str = "https://github.com/salomohutapea/streamglass/releases/";
/// Default minimum interval between automatic update checks (6 hours).
pub const DEFAULT_CHECK_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;
const RETRY_ON_FAILURE_MS: i64 = 10 * 60 * 1000;
const MAX_RELEASE_BODY_BYTES: usize = 2 * 1024 * 1024;

static SEMVER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^v?([0-9]+)\.([0-9]+)\.([0-9]+)$").expect("valid semver regex"));

/// Subset of the GitHub Releases API response used for update checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubRelease {
    #[serde(default)]
    pub draft: bool,
    pub tag_name: Option<String>,
}

/// Metadata describing an available newer Streamglass release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
}

fn cmp_decimal_str(left: &str, right: &str) -> Ordering {
    let l = left.trim_start_matches('0');
    let r = right.trim_start_matches('0');
    l.len().cmp(&r.len()).then_with(|| l.cmp(r))
}

/// Compare two `v?X.Y.Z` semantic version strings numerically.
/// Returns negative if `a < b`, positive if `a > b`, and `0` if equal or invalid.
#[must_use]
pub fn compare_versions(a: &str, b: &str) -> i64 {
    let (Some(left), Some(right)) = (SEMVER_RE.captures(a), SEMVER_RE.captures(b)) else {
        return 0;
    };
    for idx in 1..=3 {
        match cmp_decimal_str(&left[idx], &right[idx]) {
            Ordering::Less => return -1,
            Ordering::Greater => return 1,
            Ordering::Equal => {}
        }
    }
    0
}

/// Find the highest published version newer than the installed version.
///
/// Releases are tagged `vX.Y.Z`. Earlier Rust-only prereleases used `rust-vX.Y.Z`, which is still
/// accepted.
#[must_use]
pub fn parse_latest_release(
    releases: &[GithubRelease],
    current_version: &str,
) -> Option<UpdateInfo> {
    if !SEMVER_RE.is_match(current_version) {
        return None;
    }
    let (tag_name, version) = releases
        .iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            let tag = release.tag_name.as_deref()?;
            let version = tag
                .strip_prefix("rust-v")
                .or_else(|| tag.strip_prefix('v'))?;
            Some((tag, version))
        })
        .filter(|(_, version)| {
            !version.starts_with('v') && compare_versions(version, current_version) > 0
        })
        .max_by(|(_, left), (_, right)| compare_versions(left, right).cmp(&0))?;
    Some(UpdateInfo {
        version: version.to_owned(),
        url: format!("{RELEASES_PREFIX}tag/{tag_name}"),
    })
}

/// Check whether update checking is enabled (packaged build and
/// `STREAMGLASS_DISABLE_UPDATE_CHECK != "1"`).
#[must_use]
pub fn is_update_check_enabled(is_packaged: bool) -> bool {
    let env_val = std::env::var("STREAMGLASS_DISABLE_UPDATE_CHECK").ok();
    is_update_check_enabled_with_env(is_packaged, env_val.as_deref())
}

/// Testable helper evaluating update check eligibility with an explicit env value.
#[must_use]
pub fn is_update_check_enabled_with_env(
    is_packaged: bool,
    disable_update_check_env: Option<&str>,
) -> bool {
    is_packaged && disable_update_check_env != Some("1")
}

/// Boxed future returning the fetched GitHub release list.
pub type FetchReleaseFuture =
    Pin<Box<dyn Future<Output = Result<Vec<GithubRelease>, PlatformError>> + Send>>;

/// Injectable GitHub release fetcher.
pub trait UpdateFetcher: Send + Sync {
    /// Fetch the recent release metadata, including prereleases.
    fn fetch_releases(&self) -> FetchReleaseFuture;
}

/// Default HTTPS GitHub release fetcher using `hyper` + `tokio-rustls` + `rustls-native-certs`.
#[derive(Debug, Default, Clone, Copy)]
pub struct HyperUpdateFetcher;

impl UpdateFetcher for HyperUpdateFetcher {
    fn fetch_releases(&self) -> FetchReleaseFuture {
        Box::pin(async move {
            tokio::time::timeout(Duration::from_secs(8), fetch_github_releases())
                .await
                .map_err(|_| PlatformError::Timeout("Update check timed out".to_string()))?
        })
    }
}

async fn fetch_github_releases() -> Result<Vec<GithubRelease>, PlatformError> {
    use http_body_util::BodyExt;

    let mut root_store = rustls::RootCertStore::empty();
    let certs = rustls_native_certs::load_native_certs();
    for cert in certs.certs {
        let _ = root_store.add(cert);
    }
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| PlatformError::Command(e.to_string()))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));

    let tcp = TcpStream::connect("api.github.com:443").await?;
    let server_name = ServerName::try_from("api.github.com")
        .map_err(|e| PlatformError::Command(e.to_string()))?;
    let tls = connector.connect(server_name, tcp).await?;
    let io = TokioIo::new(tls);

    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| PlatformError::Command(e.to_string()))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let path = format!("/repos/{RELEASE_REPO}/releases?per_page=100");
    let req = Request::builder()
        .method("GET")
        .uri(&path)
        .header("Host", "api.github.com")
        .header("Accept", "application/vnd.github+json")
        .header("Accept-Encoding", "identity")
        .header("User-Agent", "Streamglass")
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .map_err(|e| PlatformError::Command(e.to_string()))?;

    let res = sender
        .send_request(req)
        .await
        .map_err(|e| PlatformError::Command(e.to_string()))?;
    if !res.status().is_success() {
        return Err(PlatformError::Command(format!(
            "GitHub responded {}",
            res.status().as_u16()
        )));
    }
    let bytes = http_body_util::Limited::new(res.into_body(), MAX_RELEASE_BODY_BYTES)
        .collect()
        .await
        .map_err(|e| PlatformError::Command(e.to_string()))?
        .to_bytes();
    Ok(serde_json::from_slice(&bytes)?)
}

struct CheckerState {
    last_ms: Option<i64>,
    cached: Option<UpdateInfo>,
}

/// Cached GitHub release update checker with silent failures and 10-minute retry backoff.
pub struct UpdateChecker {
    current_version: String,
    fetcher: Arc<dyn UpdateFetcher>,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    interval_ms: i64,
    state: Mutex<CheckerState>,
}

impl fmt::Debug for UpdateChecker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.state.lock();
        f.debug_struct("UpdateChecker")
            .field("current_version", &self.current_version)
            .field("interval_ms", &self.interval_ms)
            .field("last_ms", &guard.last_ms)
            .field("has_cached", &guard.cached.is_some())
            .finish()
    }
}

impl UpdateChecker {
    /// Construct an [`UpdateChecker`] with an explicit fetcher, clock, and cache interval.
    #[must_use]
    pub fn new(
        current_version: &str,
        fetcher: Arc<dyn UpdateFetcher>,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
        interval_ms: i64,
    ) -> Self {
        Self {
            current_version: current_version.to_string(),
            fetcher,
            now_ms,
            interval_ms,
            state: Mutex::new(CheckerState {
                last_ms: None,
                cached: None,
            }),
        }
    }

    /// Construct an [`UpdateChecker`] using [`HyperUpdateFetcher`] and the default 6-hour interval.
    #[must_use]
    pub fn with_defaults(current_version: &str) -> Self {
        Self::new(
            current_version,
            Arc::new(HyperUpdateFetcher),
            Arc::new(|| chrono::Utc::now().timestamp_millis()),
            DEFAULT_CHECK_INTERVAL_MS,
        )
    }

    /// Check for a newer release, returning cached info unless `force` is true or expired.
    pub async fn check(&self, force: bool) -> Option<UpdateInfo> {
        let now = (self.now_ms)();
        {
            let guard = self.state.lock();
            if !force
                && let Some(last) = guard.last_ms
                && now - last < self.interval_ms
            {
                return guard.cached.clone();
            }
        }

        match self.fetcher.fetch_releases().await {
            Ok(releases) => {
                let parsed = parse_latest_release(&releases, &self.current_version);
                let mut guard = self.state.lock();
                guard.cached = parsed.clone();
                guard.last_ms = Some((self.now_ms)());
                parsed
            }
            Err(_) => {
                let mut guard = self.state.lock();
                guard.last_ms = Some((self.now_ms)() - self.interval_ms + RETRY_ON_FAILURE_MS);
                None
            }
        }
    }
}
