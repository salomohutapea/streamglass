//! Android device inventory parsing, classification, Metro probing, and `subject_hash_old`.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::LazyLock;
use std::time::Duration;

use hyper::Request;
use hyper_util::rt::TokioIo;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpStream;

use crate::runner::PlatformError;

pub use crate::cert::subject_hash_old;

const MAX_METRO_BODY_BYTES: usize = 2 * 1024 * 1024;

static VALID_SERIAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_.:\[\]-]{1,200}$").expect("valid serial regex"));
static ADB_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\S+)\s+(device|offline|unauthorized)(?:\s+(.*))?$")
        .expect("valid adb line regex")
});
static MODEL_FIELD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\s)model:(\S+)").expect("valid model regex"));
static GETPROP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\[([^\]]+)\]: \[([^\r\n]*)\]\r?$").expect("valid getprop regex")
});
static ENDPOINT_V6_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[([0-9a-fA-F:.%]+)\]:\d+$").expect("valid v6 endpoint regex"));
static ENDPOINT_V4_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d{1,3}(?:\.\d{1,3}){3}):\d+$").expect("valid v4 endpoint regex")
});
static WIFI_SERIAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r":\d+$|\._adb-tls-connect\._tcp\.?$").expect("valid wifi serial regex")
});
static GOOGLE_PLAY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"google.*play|gphone.*user$").expect("valid play regex"));
static GOOGLE_PLAY_ROOT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"google.*play").expect("valid play root regex"));
static GOOGLE_APIS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"google_apis|sdk_gphone").expect("valid gapis regex"));
static AOSP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"aosp|sdk_phone|sdk_x86|sdk_arm").expect("valid aosp regex"));

/// Connection state reported by `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdbDeviceState {
    Device,
    Offline,
    Unauthorized,
}

impl AdbDeviceState {
    /// Return the canonical lowercase ADB state label.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Offline => "offline",
            Self::Unauthorized => "unauthorized",
        }
    }
}

impl fmt::Display for AdbDeviceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed row from `adb devices -l`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbDeviceRow {
    pub serial: String,
    pub state: AdbDeviceState,
    pub model: Option<String>,
}

/// Whether an Android target is an emulator or physical device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AndroidKind {
    Emulator,
    Physical,
}

/// Transport channel used by an Android ADB target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AndroidTransport {
    Emulator,
    Wifi,
    Usb,
}

/// System image variant detected from Android build properties.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AndroidImage {
    GooglePlay,
    GoogleApis,
    Aosp,
    Unknown,
}

/// Classified Android device metadata shown in the device inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AndroidDevice {
    pub serial: String,
    pub state: AdbDeviceState,
    pub kind: AndroidKind,
    pub transport: AndroidTransport,
    pub address: Option<String>,
    pub name: String,
    pub api_level: Option<u32>,
    pub release: Option<String>,
    pub image: AndroidImage,
    pub rootable: bool,
    pub connection: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_proxy_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_saved_global_proxy: Option<bool>,
}

/// Validate an ADB device serial against safe allowed characters.
#[must_use]
pub fn valid_serial(value: &str) -> bool {
    VALID_SERIAL_RE.is_match(value)
}

/// Parse `adb devices -l` output into validated device rows.
#[must_use]
pub fn parse_adb_devices(text: &str) -> Vec<AdbDeviceRow> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end_matches('\r');
            let caps = ADB_LINE_RE.captures(line)?;
            let serial = &caps[1];
            if !valid_serial(serial) {
                return None;
            }
            let state = match &caps[2] {
                "device" => AdbDeviceState::Device,
                "offline" => AdbDeviceState::Offline,
                "unauthorized" => AdbDeviceState::Unauthorized,
                _ => return None,
            };
            let fields = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            let model = MODEL_FIELD_RE
                .captures(fields)
                .map(|m| m[1].replace('_', " "));
            Some(AdbDeviceRow {
                serial: serial.to_string(),
                state,
                model,
            })
        })
        .collect()
}

/// Parse `adb shell getprop` output into a property map.
#[must_use]
pub fn parse_getprop(text: &str) -> HashMap<String, String> {
    GETPROP_RE
        .captures_iter(text)
        .map(|caps| (caps[1].to_string(), caps[2].to_string()))
        .collect()
}

/// Extract host part from an ADB TCP endpoint serial such as `192.168.1.42:37115` or
/// `[fe80::1]:37115`.
#[must_use]
pub fn endpoint_host(serial: &str) -> Option<String> {
    if let Some(caps) = ENDPOINT_V6_RE.captures(serial) {
        return Some(caps[1].to_string());
    }
    if let Some(caps) = ENDPOINT_V4_RE.captures(serial) {
        return Some(caps[1].to_string());
    }
    None
}

/// Classify an Android device row using `getprop` values and optional AVD name.
#[must_use]
pub fn classify_android(
    device: &AdbDeviceRow,
    props: &HashMap<String, String>,
    avd_name: Option<&str>,
) -> AndroidDevice {
    let emulator = device.serial.starts_with("emulator-")
        || props.get("ro.kernel.qemu").map(String::as_str) == Some("1")
        || props.get("ro.boot.qemu").map(String::as_str) == Some("1");

    let tags = [
        props
            .get("ro.product.name")
            .map(String::as_str)
            .unwrap_or(""),
        props
            .get("ro.system.product.name")
            .map(String::as_str)
            .unwrap_or(""),
        props.get("ro.build.tags").map(String::as_str).unwrap_or(""),
        props
            .get("ro.build.flavor")
            .map(String::as_str)
            .unwrap_or(""),
    ]
    .join(" ")
    .to_lowercase();

    let transport = if emulator {
        AndroidTransport::Emulator
    } else if WIFI_SERIAL_RE.is_match(&device.serial) {
        AndroidTransport::Wifi
    } else {
        AndroidTransport::Usb
    };

    let address = if transport == AndroidTransport::Wifi {
        endpoint_host(&device.serial)
    } else {
        None
    };

    let name = avd_name
        .filter(|s| !s.is_empty())
        .or_else(|| {
            props
                .get("ro.product.model")
                .map(String::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| device.model.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&device.serial)
        .to_string();

    let api_level = props
        .get("ro.build.version.sdk")
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<u32>().ok());

    let release = props
        .get("ro.build.version.release")
        .filter(|v| !v.is_empty())
        .cloned();

    let image = if !emulator {
        AndroidImage::Unknown
    } else if GOOGLE_PLAY_RE.is_match(&tags) {
        AndroidImage::GooglePlay
    } else if GOOGLE_APIS_RE.is_match(&tags) {
        AndroidImage::GoogleApis
    } else if AOSP_RE.is_match(&tags) {
        AndroidImage::Aosp
    } else {
        AndroidImage::Unknown
    };

    let build_type = props.get("ro.build.type").map(String::as_str);
    let rootable = emulator
        && props.get("ro.debuggable").map(String::as_str) == Some("1")
        && matches!(build_type, Some("eng" | "userdebug"))
        && !GOOGLE_PLAY_ROOT_RE.is_match(&tags);

    AndroidDevice {
        serial: device.serial.clone(),
        state: device.state.clone(),
        kind: if emulator {
            AndroidKind::Emulator
        } else {
            AndroidKind::Physical
        },
        transport,
        address,
        name,
        api_level,
        release,
        image,
        rootable,
        connection: None,
        saved_proxy_id: None,
        has_saved_global_proxy: None,
    }
}

/// Check if Metro bundler status response matches `packager-status:running`.
#[must_use]
pub fn metro_status(body: &str) -> bool {
    body.trim() == "packager-status:running"
}

/// Response returned by a Metro status endpoint fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetroProbeResult {
    pub ok: bool,
    pub body: String,
}

/// Boxed future returning whether Metro bundler is running.
pub type MetroFuture<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

/// Injectable Metro bundler prober.
pub trait MetroProber: Send + Sync {
    /// Probe whether Metro is reachable on `http://127.0.0.1:8081/status`.
    fn probe(&self) -> MetroFuture<'_>;
}

/// Default Metro prober checking `http://127.0.0.1:8081/status` with a 650ms timeout.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultMetroProber;

impl MetroProber for DefaultMetroProber {
    fn probe(&self) -> MetroFuture<'_> {
        Box::pin(probe_metro_with(default_metro_fetch))
    }
}

/// Probe Metro using a custom async fetch closure returning [`MetroProbeResult`].
pub async fn probe_metro_with<F, Fut>(fetcher: F) -> bool
where
    F: FnOnce(&'static str, Duration) -> Fut,
    Fut: Future<Output = Result<MetroProbeResult, PlatformError>>,
{
    match fetcher("http://127.0.0.1:8081/status", Duration::from_millis(650)).await {
        Ok(result) if result.ok => metro_status(&result.body),
        _ => false,
    }
}

async fn default_metro_fetch(
    _url: &'static str,
    timeout: Duration,
) -> Result<MetroProbeResult, PlatformError> {
    use http_body_util::BodyExt;

    tokio::time::timeout(timeout, async {
        let stream = TcpStream::connect("127.0.0.1:8081").await?;
        let io = TokioIo::new(stream);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
            .await
            .map_err(|e| PlatformError::Command(e.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = Request::builder()
            .method("GET")
            .uri("/status")
            .header("Host", "127.0.0.1:8081")
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .map_err(|e| PlatformError::Command(e.to_string()))?;
        let res = sender
            .send_request(req)
            .await
            .map_err(|e| PlatformError::Command(e.to_string()))?;
        let ok = res.status().is_success();
        let body_bytes = http_body_util::Limited::new(res.into_body(), MAX_METRO_BODY_BYTES)
            .collect()
            .await
            .map_err(|e| PlatformError::Command(e.to_string()))?
            .to_bytes();
        let body = String::from_utf8_lossy(&body_bytes).into_owned();
        Ok(MetroProbeResult { ok, body })
    })
    .await
    .map_err(|_| PlatformError::Timeout("Metro probe timed out".to_string()))?
}
