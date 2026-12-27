//! macOS system proxy, Keychain CA trust, iOS simulator, and Android bridge (`devices.mjs`
//! 1-to-1 port).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::task::JoinHandle;

use crate::cert;
use crate::device_inventory::{DefaultMetroProber, MetroProber};
use crate::device_setup::{
    DeviceConnectRequest, DeviceHostBridge, DeviceInventory, DevicePlatform, DeviceSetupService,
    LanInfo,
};
use crate::os::HostPlatform;
use crate::runner::{self, BoxFuture, CommandRunner, PlatformError};

static ORDER_SERVICE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\(\d+\) (.+)$").expect("valid service order regex"));
static ORDER_DEVICE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Device: ([^)]+)\)").expect("valid device order regex"));
static ROUTE_IFACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*interface:\s*(\S+)").expect("valid route iface regex"));
static PERMISSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)permission|not authorized|admin|privilege|root|access denied|authorization")
        .expect("valid permission regex")
});
static UNRECOGNIZED_SERVICE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)not a recognized network service|could not find network service")
        .expect("valid unrecognized service regex")
});
static VERIFY_DENY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^Cert Verify Result:|^SecTrustEvaluate result: kSecTrustResultDeny")
        .expect("valid verify deny regex")
});
static DIGITS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+$").expect("valid digits regex"));
static ANDROID_TAB_DEVICE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\tdevice$").expect("valid android tab device regex"));
static REVERSE_ABSENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)not found|no such reverse").expect("valid reverse absent regex")
});

/// Environment paths used to locate the Android SDK `adb` executable.
#[derive(Debug, Clone, Default)]
pub struct AdbEnv {
    pub android_home: Option<String>,
    pub android_sdk_root: Option<String>,
    pub home_dir: Option<PathBuf>,
}

impl AdbEnv {
    /// Capture Android SDK environment variables from the current process.
    #[must_use]
    pub fn from_process() -> Self {
        let home_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        Self {
            android_home: std::env::var("ANDROID_HOME").ok(),
            android_sdk_root: std::env::var("ANDROID_SDK_ROOT").ok(),
            home_dir,
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Locate the Android SDK `adb` executable across macOS, Linux, and Windows standard SDK paths
/// or `PATH`.
pub async fn find_adb(runner: &dyn CommandRunner) -> Option<String> {
    find_adb_with_env(runner, &AdbEnv::from_process()).await
}

/// Locate `adb` using explicit environment paths (testable without mutating process env).
pub async fn find_adb_with_env(runner: &dyn CommandRunner, env: &AdbEnv) -> Option<String> {
    let adb_rel = Path::new("platform-tools").join(if cfg!(windows) { "adb.exe" } else { "adb" });
    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in [&env.android_home, &env.android_sdk_root]
        .into_iter()
        .flatten()
    {
        let p = Path::new(root);
        if !root.is_empty() && p.is_absolute() {
            candidates.push(p.join(&adb_rel));
        }
    }
    if let Some(ref home) = env.home_dir
        && home.is_absolute()
    {
        if cfg!(target_os = "macos") {
            candidates.push(home.join("Library/Android/sdk").join(&adb_rel));
            candidates.push(home.join("Android/Sdk").join(&adb_rel));
        } else if cfg!(target_os = "windows") {
            candidates.push(
                home.join("AppData")
                    .join("Local")
                    .join("Android")
                    .join("Sdk")
                    .join(&adb_rel),
            );
        } else {
            candidates.push(home.join("Android/Sdk").join(&adb_rel));
            candidates.push(home.join("Library/Android/sdk").join(&adb_rel));
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let local_path = PathBuf::from(local);
        if local_path.is_absolute() {
            candidates.push(local_path.join("Android").join("Sdk").join(&adb_rel));
        }
    }

    #[cfg(not(windows))]
    {
        let path_hit = if let Some(hit) =
            runner::run_optional(runner, "/usr/bin/which", &["adb"], Duration::from_secs(15)).await
        {
            Some(hit)
        } else {
            runner::run_optional(runner, "which", &["adb"], Duration::from_secs(15)).await
        };
        if let Some(from_path) = path_hit
            && !from_path.is_empty()
            && Path::new(&from_path).is_absolute()
        {
            candidates.push(PathBuf::from(from_path));
        }
    }
    #[cfg(windows)]
    if let Some(out) =
        runner::run_optional(runner, "where", &["adb"], Duration::from_secs(15)).await
        && let Some(first) = out.lines().map(str::trim).find(|l| !l.is_empty())
        && Path::new(first).is_absolute()
    {
        candidates.push(PathBuf::from(first));
    }

    let mut seen = HashSet::new();
    for candidate in candidates {
        if seen.insert(candidate.clone()) && is_executable_file(&candidate) {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

/// Build [`LanInfo`] from LAN addresses, proxy/setup ports, and whether LAN access is enabled.
#[must_use]
pub fn get_lan_info(lan_addresses: &[String], enabled: bool, setup_port: u16) -> LanInfo {
    let address = lan_addresses.first().cloned();
    let setup_url = address
        .as_ref()
        .filter(|_| enabled)
        .map(|addr| format!("http://{addr}:{setup_port}"));
    LanInfo {
        enabled,
        address,
        setup_url,
    }
}

/// Installation and SSL trust status of the Streamglass root CA in macOS Keychains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacCertificateStatus {
    pub installed: bool,
    pub trusted: Option<bool>,
}

/// Match both Rust's `std::env::consts::OS` (`"macos"`) and Node-compatible test values
/// (`"darwin"`).
pub(crate) fn is_macos_platform(platform: &str) -> bool {
    HostPlatform::from_os_str(platform) == HostPlatform::MacOs
}

/// Check whether `certificate_path` is installed in macOS Keychains and SSL-trusted
/// (`macCertificateStatus`).
pub async fn mac_certificate_status(
    runner: &dyn CommandRunner,
    certificate_path: &Path,
    platform: &str,
) -> Option<MacCertificateStatus> {
    if !is_macos_platform(platform) {
        return None;
    }
    let pem = tokio::fs::read_to_string(certificate_path).await.ok()?;
    let cert = cert::parse_public_certificate(&pem).ok()?;
    let fingerprint = cert::sha256_hex_upper(&cert.der);
    let hash_line = format!("SHA-256 hash: {fingerprint}");

    let (default_res, system_res) = tokio::join!(
        runner::run_trimmed(
            runner,
            "/usr/bin/security",
            &["find-certificate", "-a", "-Z"],
            Duration::from_secs(3),
        ),
        runner::run_trimmed(
            runner,
            "/usr/bin/security",
            &[
                "find-certificate",
                "-a",
                "-Z",
                "/Library/Keychains/System.keychain",
            ],
            Duration::from_secs(3),
        ),
    );

    let has_hash = |res: &Result<String, PlatformError>| {
        res.as_ref()
            .is_ok_and(|out| out.lines().any(|l| l.trim_end_matches('\r') == hash_line))
    };

    let installed = has_hash(&default_res) || has_hash(&system_res);
    if !installed {
        return if default_res.is_ok() && system_res.is_ok() {
            Some(MacCertificateStatus {
                installed: false,
                trusted: None,
            })
        } else {
            None
        };
    }

    let cert_str = certificate_path.to_string_lossy().into_owned();
    match runner::run_trimmed(
        runner,
        "/usr/bin/security",
        &["verify-cert", "-c", &cert_str, "-p", "ssl", "-l", "-L"],
        Duration::from_secs(3),
    )
    .await
    {
        Ok(_) => Some(MacCertificateStatus {
            installed: true,
            trusted: Some(true),
        }),
        Err(err) => {
            let rejected = VERIFY_DENY_RE.is_match(err.stderr_text());
            Some(MacCertificateStatus {
                installed: true,
                trusted: if rejected { Some(false) } else { None },
            })
        }
    }
}

/// Persisted macOS system-proxy monitoring intent (`mac-monitor.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MacMonitorIntent {
    pub enabled: bool,
    #[serde(rename = "override")]
    pub override_target: Option<String>,
}

/// Saved original proxy endpoint for a single `networksetup` protocol (`web` or `secureweb`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedProxyEndpoint {
    pub enabled: bool,
    pub host: String,
    pub port: String,
}

/// Discovered macOS network service and its current Streamglass proxy status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkServiceInfo {
    pub id: String,
    pub name: String,
    pub interface: Option<String>,
    pub active: bool,
    pub proxy_enabled: bool,
    pub can_restore: bool,
}

/// Available iOS simulator reported by `xcrun simctl list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimulatorInfo {
    pub id: String,
    pub name: String,
    pub state: String,
}

/// Minimal online Android device entry for legacy [`DeviceListResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyAndroidInfo {
    pub id: String,
    pub name: String,
}

/// Combined device, network service, certificate, and monitor inventory response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceListResponse {
    pub simulator_notice: String,
    pub simulators: Vec<SimulatorInfo>,
    pub android: Vec<LegacyAndroidInfo>,
    pub network_services: Vec<NetworkServiceInfo>,
    pub active_network_id: Option<String>,
    pub network_notice: String,
    pub adb_available: bool,
    pub simulator_tools_available: bool,
    pub saved_proxy_targets: Vec<String>,
    pub certificate_path: PathBuf,
    pub mac_certificate: Option<MacCertificateStatus>,
    pub proxy_port: u16,
    pub monitor_target: Option<String>,
    pub monitor_enabled: bool,
    pub monitor_override: Option<String>,
    pub monitor_error: String,
    /// The last monitor failure was a missing permission (no admin rights, or the prompt was
    /// declined). The UI offers manual proxy steps instead of showing `monitor_error`.
    #[serde(default)]
    pub monitor_needs_manual_proxy: bool,
}

/// Snapshot of macOS network services and system proxy monitor state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorStatusResponse {
    pub network_services: Vec<NetworkServiceInfo>,
    pub active_network_id: Option<String>,
    pub network_notice: String,
    pub monitor_enabled: bool,
    pub monitor_override: Option<String>,
    pub monitor_error: String,
    pub saved_proxy_targets: Vec<String>,
}

/// Result returned when reverting Streamglass-owned proxy settings on application quit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuitPrepareResult {
    pub remaining_proxy_targets: Vec<String>,
    pub errors: Vec<String>,
}

/// Input payload for [`DeviceService::perform`].
#[derive(Debug, Clone, Default)]
pub struct DeviceActionInput {
    pub action: String,
    pub target: Option<String>,
    pub network_target: Option<String>,
    pub metro: Option<bool>,
    pub only_owned: bool,
}

/// Outcome returned by [`DeviceService::perform`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerformActionResult {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<DeviceListResponse>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProxyRestoreTrigger {
    Manual,
    Automatic,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestoreScope {
    AllSaved,
    OnlyOwned,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActionOrigin {
    Interactive,
    BackgroundRestore,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryScope {
    FullList,
    NetworkOnly,
}

#[derive(Clone)]
struct NetworkObservation {
    network_services: Vec<NetworkServiceInfo>,
    active_network_id: Option<String>,
    network_notice: String,
}

/// Store a monitor failure, remembering whether it was a missing permission.
fn record_monitor_error(state: &Mutex<MacCoreState>, err: &PlatformError) {
    let mut st = state.lock();
    st.monitor_error = err.to_string();
    st.monitor_permission = err.is_proxy_permission();
}

struct MacCoreState {
    monitor_error: String,
    /// `monitor_error` came from a [`PlatformError::ProxyPermission`].
    monitor_permission: bool,
    network_cache: Option<Vec<NetworkServiceInfo>>,
    observed_network: Option<NetworkObservation>,
    admin_membership: Option<bool>,
    last_network: Option<String>,
    timer: Option<JoinHandle<()>>,
}

fn is_streamglass_proxy_enabled(text: &str, proxy_port: u16) -> bool {
    let mut has_enabled = false;
    let mut has_server = false;
    let mut has_port = false;
    let port_str = proxy_port.to_string();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line == "Enabled: Yes" {
            has_enabled = true;
        } else if line == "Server: 127.0.0.1" {
            has_server = true;
        } else if let Some(port) = line.strip_prefix("Port: ")
            && port == port_str
        {
            has_port = true;
        }
    }
    has_enabled && has_server && has_port
}

/// Whether `endpoint` is a proxy on this Mac that no longer accepts connections, such as one left
/// behind by an app that has since quit. Turning it back on would leave the Mac offline.
async fn is_dead_local_proxy(endpoint: &SavedProxyEndpoint) -> bool {
    if !matches!(endpoint.host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return false;
    }
    let Ok(port) = endpoint.port.parse::<u16>() else {
        return false;
    };
    let connect = tokio::net::TcpStream::connect((endpoint.host.as_str(), port));
    !matches!(
        tokio::time::timeout(Duration::from_secs(1), connect).await,
        Ok(Ok(_))
    )
}

/// Core macOS proxy, Keychain, and journal engine shared with [`DeviceSetupService`].
pub struct MacProxyCore {
    pub data_dir: PathBuf,
    pub certificate_path: PathBuf,
    pub proxy_port: Arc<AtomicU16>,
    pub platform: String,
    pub adb_env: AdbEnv,
    pub runner: Arc<dyn CommandRunner>,
    pub ensure_proxy_listening_fn:
        Arc<dyn Fn() -> BoxFuture<'static, Result<(), PlatformError>> + Send + Sync>,
    pub proxy_listening_fn: Arc<dyn Fn() -> bool + Send + Sync>,
    pub get_lan_info_fn:
        Arc<dyn Fn() -> BoxFuture<'static, Result<LanInfo, PlatformError>> + Send + Sync>,
    pub action_queue: Arc<tokio::sync::Mutex<()>>,
    state: Mutex<MacCoreState>,
    suspended: AtomicBool,
    monitor_tick_pending: AtomicBool,
}

impl fmt::Debug for MacProxyCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MacProxyCore")
            .field("data_dir", &self.data_dir)
            .field("certificate_path", &self.certificate_path)
            .field("proxy_port", &self.proxy_port())
            .field("platform", &self.platform)
            .field("suspended", &self.suspended.load(Ordering::Relaxed))
            .finish()
    }
}

impl MacProxyCore {
    /// Return the current proxy port used for macOS network setup and verification.
    #[must_use]
    pub fn proxy_port(&self) -> u16 {
        self.proxy_port.load(Ordering::Acquire)
    }

    fn intent_path(&self) -> PathBuf {
        self.data_dir.join("mac-monitor.json")
    }

    fn state_path(&self) -> PathBuf {
        self.data_dir.join("device-proxy-state.json")
    }

    async fn run(
        &self,
        file: &str,
        args: &[&str],
        timeout_ms: u64,
    ) -> Result<String, PlatformError> {
        runner::run_trimmed(&*self.runner, file, args, Duration::from_millis(timeout_ms)).await
    }

    async fn optional(&self, file: &str, args: &[&str]) -> Option<String> {
        runner::run_optional(&*self.runner, file, args, Duration::from_secs(15)).await
    }

    async fn read_intent(&self) -> Result<Option<MacMonitorIntent>, PlatformError> {
        match tokio::fs::read_to_string(self.intent_path()).await {
            Ok(text) => {
                let raw: Value = serde_json::from_str(&text)?;
                if let Some(obj) = raw.as_object() {
                    if let Some(enabled) = obj.get("enabled").and_then(|v| v.as_bool()) {
                        let override_target = obj
                            .get("override")
                            .and_then(|v| v.as_str())
                            .map(str::to_string);
                        return Ok(Some(MacMonitorIntent {
                            enabled,
                            override_target,
                        }));
                    }
                    let legacy_enabled = obj.get("target").is_some_and(|v| match v {
                        Value::String(s) => !s.is_empty(),
                        Value::Bool(b) => *b,
                        Value::Null => false,
                        _ => true,
                    });
                    return Ok(Some(MacMonitorIntent {
                        enabled: legacy_enabled,
                        override_target: None,
                    }));
                }
                Ok(None)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    async fn save_intent(&self, intent: &MacMonitorIntent) -> Result<(), PlatformError> {
        let data = serde_json::to_vec(intent)?;
        cert::write_private_atomic(&self.intent_path(), &data).await
    }

    /// Read the persisted `device-proxy-state.json` map, returning an empty map if missing.
    pub async fn read_state_map(&self) -> Result<Map<String, Value>, PlatformError> {
        match tokio::fs::read_to_string(self.state_path()).await {
            Ok(text) => {
                let val: Value = serde_json::from_str(&text)?;
                Ok(val.as_object().cloned().unwrap_or_default())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
            Err(e) => Err(e.into()),
        }
    }

    /// Atomically persist `state` to `device-proxy-state.json` with private permissions.
    pub async fn save_state_map(&self, state: Map<String, Value>) -> Result<(), PlatformError> {
        let data = serde_json::to_vec(&Value::Object(state))?;
        cert::write_private_atomic(&self.state_path(), &data).await
    }

    async fn is_administrator(&self) -> bool {
        if let Some(cached) = self.state.lock().admin_membership {
            return cached;
        }
        let groups = self.optional("/usr/bin/id", &["-Gn"]).await;
        let is_admin = groups
            .as_deref()
            .is_some_and(|g| g.split_whitespace().any(|token| token == "admin"));
        self.state.lock().admin_membership = Some(is_admin);
        is_admin
    }

    async fn elevated(&self, commands: &[Vec<String>]) -> Result<(), PlatformError> {
        let joined = commands
            .iter()
            .map(|parts| {
                parts
                    .iter()
                    .map(|p| runner::shell_quote(p))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join(" && ");
        if joined.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(PlatformError::InvalidInput(
                "Command contains unsupported control characters".to_string(),
            ));
        }
        let escaped = joined.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!("do shell script \"{escaped}\" with administrator privileges");
        self.run("/usr/bin/osascript", &["-e", &script], 120_000)
            .await?;
        Ok(())
    }

    /// Run `networksetup` changes. `networksetup` refuses accounts without permission instead of
    /// asking for a password, so with `allow_admin` false nothing is ever shown to the user.
    ///
    /// Only **Disable capture** may pass `allow_admin`. Turning the proxy on never does: a proxy
    /// that needed a password to turn on could not be turned off silently on quit, which would
    /// leave the Mac offline.
    async fn configure_network(
        &self,
        commands: &[Vec<String>],
        allow_admin: bool,
    ) -> Result<(), PlatformError> {
        let mut first_err: Option<PlatformError> = None;
        for cmd in commands {
            let file = &cmd[0];
            let args: Vec<&str> = cmd[1..].iter().map(String::as_str).collect();
            match self.run(file, &args, 15000).await {
                Ok(output) => {
                    if PERMISSION_RE.is_match(&output) {
                        first_err = Some(PlatformError::Command(output));
                        break;
                    }
                }
                Err(err) => {
                    first_err = Some(err);
                    break;
                }
            }
        }
        let Some(error) = first_err else {
            return Ok(());
        };
        let text = error.combined_text();
        let networksetup_failure =
            text.contains("/usr/sbin/networksetup") && !UNRECOGNIZED_SERVICE_RE.is_match(&text);
        if !PERMISSION_RE.is_match(&text) && !networksetup_failure {
            return Err(error);
        }
        if !allow_admin {
            return Err(PlatformError::ProxyPermission(
                "macOS does not let this account change network proxies without a password, so \
                 they were left as they are. Ask IT to configure the HTTP/HTTPS proxy, or set \
                 the proxy inside your app."
                    .to_string(),
            ));
        }
        if !self.is_administrator().await {
            return Err(PlatformError::ProxyPermission(
                "This account cannot change system proxy settings. Ask IT to configure the \
                 HTTP/HTTPS proxy, or set the proxy inside your app. Certificate setup remains \
                 available without system proxy access."
                    .to_string(),
            ));
        }
        self.elevated(commands).await.map_err(|cause| {
            PlatformError::ProxyPermission(format!(
                "macOS requires administrator approval for network proxy changes. Use an \
                 administrator account or configure HTTP/HTTPS proxies manually in Network \
                 settings. {cause}"
            ))
        })
    }

    fn parse_networksetup_fields(text: &str) -> HashMap<String, String> {
        let mut map = HashMap::new();
        for line in text.lines() {
            if let Some(idx) = line.find(": ") {
                map.insert(line[..idx].to_string(), line[idx + 2..].to_string());
            }
        }
        map
    }

    async fn verify_network(
        &self,
        target: &str,
        expected: &[(&str, SavedProxyEndpoint)],
    ) -> Result<(), PlatformError> {
        for (proxy_type, previous) in expected {
            let flag = format!("-get{proxy_type}proxy");
            let text = self
                .run("/usr/sbin/networksetup", &[&flag, target], 15000)
                .await?;
            let fields = Self::parse_networksetup_fields(&text);
            let enabled_str = if previous.enabled { "Yes" } else { "No" };
            let enabled_ok = fields.get("Enabled").map(String::as_str) == Some(enabled_str);
            let host_ok = previous.host.is_empty()
                || (fields.get("Server").map(String::as_str) == Some(previous.host.as_str())
                    && fields.get("Port").map(String::as_str) == Some(previous.port.as_str()));
            if !enabled_ok || !host_ok {
                return Err(PlatformError::Command(
                    "Network proxy settings did not match the requested configuration. Saved \
                     original settings are retained; check macOS Network settings."
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    async fn restore_mac_proxies(
        &self,
        state: &mut Map<String, Value>,
        trigger: ProxyRestoreTrigger,
        scope: RestoreScope,
    ) -> Vec<String> {
        let mut failures = Vec::new();
        let mac_keys: Vec<String> = state
            .keys()
            .filter(|k| k.starts_with("mac:"))
            .cloned()
            .collect();
        let current_port = self.proxy_port();
        let automatic = trigger == ProxyRestoreTrigger::Automatic;
        let only_owned = scope == RestoreScope::OnlyOwned;

        for key in mac_keys {
            let target = &key["mac:".len()..];
            let outcome: Result<(), PlatformError> = async {
                let entry = state[&key].as_object().cloned().unwrap_or_default();
                let applied_port = entry
                    .get("appliedPort")
                    .and_then(|v| v.as_u64())
                    .map(|p| p as u16)
                    .unwrap_or(current_port);

                let mut expected: Vec<(&str, SavedProxyEndpoint)> = Vec::new();
                // The user or IT pointed the Mac at Streamglass before capture was enabled.
                let mut set_by_others = true;
                for proxy_type in ["web", "secureweb"] {
                    let Some(prev_val) = entry.get(proxy_type) else {
                        continue;
                    };
                    let previous =
                        SavedProxyEndpoint::deserialize(prev_val).unwrap_or(SavedProxyEndpoint {
                            enabled: false,
                            host: String::new(),
                            port: String::new(),
                        });
                    if only_owned {
                        let flag = format!("-get{proxy_type}proxy");
                        let current = self
                            .run("/usr/sbin/networksetup", &[&flag, target], 15000)
                            .await?;
                        if !is_streamglass_proxy_enabled(&current, applied_port) {
                            continue;
                        }
                    }
                    set_by_others &= previous.enabled
                        && previous.host == "127.0.0.1"
                        && previous.port == applied_port.to_string();
                    let own_listener = automatic
                        && previous.host == "127.0.0.1"
                        && previous.port == current_port.to_string();
                    let adjusted = if previous.enabled
                        && (own_listener || is_dead_local_proxy(&previous).await)
                    {
                        SavedProxyEndpoint {
                            enabled: false,
                            ..previous
                        }
                    } else {
                        previous
                    };
                    expected.push((proxy_type, adjusted));
                }

                let mut commands: Vec<Vec<String>> = Vec::new();
                for (proxy_type, previous) in &expected {
                    if !previous.host.is_empty() {
                        commands.push(vec![
                            "/usr/sbin/networksetup".to_string(),
                            format!("-set{proxy_type}proxy"),
                            target.to_string(),
                            previous.host.clone(),
                            previous.port.clone(),
                        ]);
                    }
                    commands.push(vec![
                        "/usr/sbin/networksetup".to_string(),
                        format!("-set{proxy_type}proxystate"),
                        target.to_string(),
                        if previous.enabled {
                            "on".to_string()
                        } else {
                            "off".to_string()
                        },
                    ]);
                }

                match self.configure_network(&commands, !automatic).await {
                    Ok(()) => self.verify_network(target, &expected).await?,
                    // Not our change and not ours to undo, so there is nothing to report.
                    Err(err) if automatic && set_by_others && err.is_proxy_permission() => {
                        tracing::info!(%target, "left a proxy configured outside Streamglass");
                    }
                    Err(err) => return Err(err),
                }
                state.remove(&key);
                self.save_state_map(state.clone()).await?;
                Ok(())
            }
            .await;

            if let Err(err) = outcome {
                failures.push(format!("{target}: {err}"));
            }
        }
        failures
    }

    async fn trust_mac_certificate(&self) -> Result<(), PlatformError> {
        let keychain = self
            .adb_env
            .home_dir
            .clone()
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("/"))
            .join("Library/Keychains/login.keychain-db");
        let keychain_str = keychain.to_string_lossy().into_owned();
        let cert_str = self.certificate_path.to_string_lossy().into_owned();
        self.run(
            "/usr/bin/security",
            &[
                "add-trusted-cert",
                "-r",
                "trustRoot",
                "-p",
                "ssl",
                "-k",
                &keychain_str,
                &cert_str,
            ],
            120_000,
        )
        .await?;
        Ok(())
    }

    async fn networks(&self, refresh: bool) -> NetworkObservation {
        let cached = if refresh {
            None
        } else {
            self.state.lock().network_cache.clone()
        };

        let base_services = match cached {
            Some(c) => c,
            None => {
                let (services_text, order_text) = tokio::join!(
                    self.optional("/usr/sbin/networksetup", &["-listallnetworkservices"]),
                    self.optional("/usr/sbin/networksetup", &["-listnetworkserviceorder"]),
                );
                let mut interfaces: HashMap<String, String> = HashMap::new();
                let mut current_service: Option<String> = None;
                for line in order_text.as_deref().unwrap_or("").lines() {
                    if let Some(caps) = ORDER_SERVICE_RE.captures(line) {
                        current_service = Some(caps[1].to_string());
                    }
                    if let Some(caps) = ORDER_DEVICE_RE.captures(line)
                        && let Some(svc) = current_service.take()
                    {
                        interfaces.insert(svc, caps[1].to_string());
                    }
                }
                let parsed: Vec<NetworkServiceInfo> = services_text
                    .as_deref()
                    .unwrap_or("")
                    .lines()
                    .skip(1)
                    .filter(|name| !name.is_empty() && !name.starts_with('*'))
                    .map(|name| NetworkServiceInfo {
                        id: name.to_string(),
                        name: name.to_string(),
                        interface: interfaces.get(name).cloned(),
                        active: false,
                        proxy_enabled: false,
                        can_restore: false,
                    })
                    .collect();
                self.state.lock().network_cache = Some(parsed.clone());
                parsed
            }
        };

        let (route4, route6) = tokio::join!(
            self.optional("/sbin/route", &["-n", "get", "default"]),
            self.optional("/sbin/route", &["-n", "get", "-inet6", "default"]),
        );
        let mut routes = Vec::new();
        let mut seen_routes = HashSet::new();
        for text in [route4, route6].into_iter().flatten() {
            if let Some(caps) = ROUTE_IFACE_RE.captures(&text)
                && seen_routes.insert(caps[1].to_string())
            {
                routes.push(caps[1].to_string());
            }
        }

        let candidates: Vec<&NetworkServiceInfo> = base_services
            .iter()
            .filter(|s| {
                s.interface
                    .as_deref()
                    .is_some_and(|iface| routes.iter().any(|r| r == iface))
            })
            .collect();

        let active_network_id = if candidates.len() == 1
            && routes
                .iter()
                .all(|dev| Some(dev.as_str()) == candidates[0].interface.as_deref())
        {
            Some(candidates[0].id.clone())
        } else {
            None
        };

        let network_notice = if let Some(ref id) = active_network_id {
            let iface = candidates[0].interface.as_deref().unwrap_or("");
            format!(
                "Active network: {id} ({iface}). Mac monitoring follows network changes \
                 automatically."
            )
        } else if !routes.is_empty() {
            "Multiple default networks or a VPN prevent automatic selection. Use the advanced \
             network override."
                .to_string()
        } else {
            "Waiting for an active network. Mac monitoring will resume when it connects."
                .to_string()
        };

        let services = base_services
            .into_iter()
            .map(|mut s| {
                s.active = active_network_id.as_deref() == Some(s.id.as_str());
                s
            })
            .collect::<Vec<_>>();

        let obs = NetworkObservation {
            network_services: services,
            active_network_id,
            network_notice,
        };
        self.state.lock().observed_network = Some(obs.clone());
        obs
    }

    /// List simulators, legacy ADB devices, macOS network services, and monitor status.
    pub async fn list(&self) -> Result<DeviceListResponse, PlatformError> {
        let adb = find_adb_with_env(&*self.runner, &self.adb_env).await;
        let (sim_text, android_text, network, state, intent, mac_cert) = tokio::join!(
            self.optional(
                "/usr/bin/xcrun",
                &["simctl", "list", "devices", "available", "--json"],
            ),
            async {
                match adb.as_deref() {
                    Some(bin) => self.optional(bin, &["devices"]).await,
                    None => None,
                }
            },
            async {
                if is_macos_platform(&self.platform) {
                    self.networks(true).await
                } else {
                    NetworkObservation {
                        network_services: Vec::new(),
                        active_network_id: None,
                        network_notice: "macOS required".to_string(),
                    }
                }
            },
            self.read_state_map(),
            self.read_intent(),
            mac_certificate_status(&*self.runner, &self.certificate_path, &self.platform),
        );
        let state = state?;
        let intent = intent?;
        let proxy_port = self.proxy_port();

        let mut simulators = Vec::new();
        if let Some(devices_map) = sim_text
            .as_deref()
            .and_then(|txt| serde_json::from_str::<Value>(txt).ok())
            .and_then(|val| val.get("devices").and_then(|d| d.as_object()).cloned())
        {
            for value in devices_map.into_values() {
                let Some(arr) = value.as_array() else {
                    continue;
                };
                for item in arr {
                    simulators.push(SimulatorInfo {
                        id: item
                            .get("udid")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        name: item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        state: item
                            .get("state")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    });
                }
            }
        }

        let android: Vec<LegacyAndroidInfo> = android_text
            .as_deref()
            .unwrap_or("")
            .lines()
            .skip(1)
            .filter(|line| ANDROID_TAB_DEVICE_RE.is_match(line.trim_end_matches('\r')))
            .filter_map(|line| {
                line.split('\t').next().map(|id| LegacyAndroidInfo {
                    id: id.to_string(),
                    name: id.to_string(),
                })
            })
            .collect();

        let mut network_services = network.network_services;
        for service in &mut network_services {
            service.active = network.active_network_id.as_deref() == Some(service.id.as_str());
            let web_args = ["-getwebproxy", service.id.as_str()];
            let sec_args = ["-getsecurewebproxy", service.id.as_str()];
            let (web, secureweb) = tokio::join!(
                self.optional("/usr/sbin/networksetup", &web_args),
                self.optional("/usr/sbin/networksetup", &sec_args),
            );
            service.proxy_enabled = [web, secureweb]
                .into_iter()
                .all(|opt| opt.is_some_and(|text| is_streamglass_proxy_enabled(&text, proxy_port)));
            service.can_restore = state.contains_key(&format!("mac:{}", service.id));
        }

        let simulator_notice = if sim_text.is_none() {
            "Simulator tools are unavailable or could not be queried. Check full Xcode, its \
             selected developer directory, and Simulator availability, then refresh."
                .to_string()
        } else if simulators.iter().any(|s| s.state == "Booted") {
            "Select a booted simulator and prepare capture to trust certificates and enable the \
             Mac proxy."
                .to_string()
        } else {
            "No booted simulator detected. Boot a simulator in Xcode or Simulator, then refresh."
                .to_string()
        };

        let monitor_enabled = intent.as_ref().is_some_and(|i| i.enabled);
        let monitor_override = intent.as_ref().and_then(|i| i.override_target.clone());
        let monitor_target = if monitor_enabled {
            monitor_override
                .clone()
                .or_else(|| network.active_network_id.clone())
        } else {
            None
        };
        let (monitor_error, monitor_needs_manual_proxy) = {
            let st = self.state.lock();
            (st.monitor_error.clone(), st.monitor_permission)
        };

        Ok(DeviceListResponse {
            simulator_notice,
            simulators,
            android,
            network_services,
            active_network_id: network.active_network_id,
            network_notice: network.network_notice,
            adb_available: adb.is_some(),
            simulator_tools_available: sim_text.is_some(),
            saved_proxy_targets: state.keys().cloned().collect(),
            certificate_path: self.certificate_path.clone(),
            mac_certificate: mac_cert,
            proxy_port,
            monitor_target,
            monitor_enabled,
            monitor_override,
            monitor_error,
            monitor_needs_manual_proxy,
        })
    }

    fn check_public_cert_text(pem: &str) -> Result<(), PlatformError> {
        if !pem.contains("-----BEGIN CERTIFICATE-----") || pem.contains("PRIVATE KEY") {
            return Err(PlatformError::InvalidInput(
                "A public PEM certificate is required".to_string(),
            ));
        }
        Ok(())
    }

    async fn perform_action_inner(
        &self,
        input: DeviceActionInput,
        origin: ActionOrigin,
        scope: QueryScope,
        devices_service: Option<&Arc<MacProxyCore>>,
    ) -> Result<PerformActionResult, PlatformError> {
        let action = input.action.as_str();
        let restoring = origin == ActionOrigin::BackgroundRestore;
        let network_only = scope == QueryScope::NetworkOnly;
        let proxy_port = self.proxy_port();

        if matches!(
            action,
            "mac-trust-ca"
                | "simulator-install-ca"
                | "simulator-prepare"
                | "simulator-certificates"
                | "android-install-ca"
        ) {
            let cert_text = tokio::fs::read_to_string(&self.certificate_path).await?;
            Self::check_public_cert_text(&cert_text)?;
        }

        let (mut network_services, active_network_id, simulators, android) = if network_only {
            let obs = self.networks(false).await;
            (
                obs.network_services,
                obs.active_network_id,
                Vec::new(),
                Vec::new(),
            )
        } else {
            let inv = self.list().await?;
            (
                inv.network_services,
                inv.active_network_id,
                inv.simulators,
                inv.android,
            )
        };

        let mut state = self.read_state_map().await?;
        let target_str = input.target.as_deref();
        let require_id = |ids: &[&str]| -> Result<String, PlatformError> {
            match target_str {
                Some(t) if ids.contains(&t) => Ok(t.to_string()),
                _ => Err(PlatformError::InvalidInput(
                    "Select an available device or network service".to_string(),
                )),
            }
        };

        if matches!(action, "simulator-prepare" | "simulator-certificates") {
            if !is_macos_platform(&self.platform) {
                return Err(PlatformError::InvalidInput("macOS required".to_string()));
            }
            let sim_ids: Vec<&str> = simulators.iter().map(|s| s.id.as_str()).collect();
            let sim_id = require_id(&sim_ids)?;
            if simulators
                .iter()
                .find(|s| s.id == sim_id)
                .is_none_or(|s| s.state != "Booted")
            {
                return Err(PlatformError::InvalidInput(
                    "Boot the selected simulator first".to_string(),
                ));
            }
            let network = input
                .network_target
                .as_deref()
                .or(active_network_id.as_deref());
            if action == "simulator-prepare"
                && !network.is_some_and(|n| network_services.iter().any(|s| s.id == n))
            {
                return Err(PlatformError::InvalidInput(
                    "Select an available Mac network service".to_string(),
                ));
            }

            let mut completed = "No setup steps completed".to_string();
            let cert_str = self.certificate_path.to_string_lossy().into_owned();
            let cert_steps: Result<(), PlatformError> = async {
                if action == "simulator-prepare" {
                    (self.ensure_proxy_listening_fn)().await?;
                    completed = "Proxy listener started".to_string();
                }
                self.trust_mac_certificate().await?;
                completed = if action == "simulator-prepare" {
                    format!("{completed}; Mac user certificate trusted")
                } else {
                    "Mac user certificate trusted".to_string()
                };
                self.run(
                    "/usr/bin/xcrun",
                    &["simctl", "keychain", &sim_id, "add-root-cert", &cert_str],
                    15000,
                )
                .await?;
                completed.push_str("; simulator certificate installed");
                Ok(())
            }
            .await;

            if let Err(err) = cert_steps {
                return Err(PlatformError::Command(format!(
                    "{completed}. Setup did not finish: {err}"
                )));
            }

            if action == "simulator-prepare" {
                let enable_res = Box::pin(self.perform_action_inner(
                    DeviceActionInput {
                        action: "mac-enable-proxy".to_string(),
                        target: input.network_target.clone(),
                        ..Default::default()
                    },
                    ActionOrigin::Interactive,
                    QueryScope::FullList,
                    devices_service,
                ))
                .await;
                if let Err(err) = enable_res {
                    if err.is_proxy_permission() {
                        return Ok(PerformActionResult {
                            // No admin rights (or the prompt was declined): not an error. The
                            // UI offers manual proxy steps; `partial` marks this case.
                            message: format!(
                                "{completed}. Set the Mac proxy to 127.0.0.1:{proxy_port} \
                                 manually: System Settings › Wi-Fi › Details › Proxies, then turn \
                                 on Web proxy (HTTP) and Secure web proxy (HTTPS). Simulator apps \
                                 follow the Mac's system proxy. Then add API domains to the TLS \
                                 allowlist."
                            ),
                            partial: Some(true),
                            devices: Some(self.list().await?),
                        });
                    }
                    return Err(PlatformError::Command(format!(
                        "{completed}. Setup did not finish: {err}"
                    )));
                }
                return Ok(PerformActionResult {
                    message: "Simulator capture prepared. Mac monitor stays enabled across app \
                              restarts. Add API domains to the TLS allowlist, then reload the \
                              simulator app. Existing capture pause is unchanged."
                        .to_string(),
                    partial: None,
                    devices: Some(self.list().await?),
                });
            }

            return Ok(PerformActionResult {
                message: "Mac user and simulator certificates installed. System proxy settings \
                          are unchanged. Configure the proxy inside your app or ask IT to \
                          configure the network proxy, then add API domains to the TLS allowlist."
                    .to_string(),
                partial: None,
                devices: Some(self.list().await?),
            });
        }

        if action == "mac-trust-ca" {
            if !is_macos_platform(&self.platform) {
                return Err(PlatformError::InvalidInput("macOS required".to_string()));
            }
            self.trust_mac_certificate().await?;
        } else if action == "simulator-install-ca" {
            let sim_ids: Vec<&str> = simulators.iter().map(|s| s.id.as_str()).collect();
            let sim_id = require_id(&sim_ids)?;
            let Some(sim) = simulators.iter().find(|s| s.id == sim_id) else {
                return Err(PlatformError::InvalidInput(
                    "Select an available device or network service".to_string(),
                ));
            };
            if sim.state != "Booted" {
                return Err(PlatformError::InvalidInput(
                    "Boot the selected simulator first".to_string(),
                ));
            }
            let cert_str = self.certificate_path.to_string_lossy().into_owned();
            self.run(
                "/usr/bin/xcrun",
                &["simctl", "keychain", &sim_id, "add-root-cert", &cert_str],
                15000,
            )
            .await?;
            return Ok(PerformActionResult {
                message: format!(
                    "Certificate installed in {}. Enable Mac capture on the active network and \
                     add the intended domains to the TLS allowlist, then reload the simulator app \
                     or page.",
                    sim.name
                ),
                partial: None,
                devices: Some(self.list().await?),
            });
        } else if matches!(action, "android-reverse" | "android-reverse-remove") {
            let android_ids: Vec<&str> = android.iter().map(|a| a.id.as_str()).collect();
            let serial = require_id(&android_ids)?;
            let adb = find_adb_with_env(&*self.runner, &self.adb_env)
                .await
                .ok_or_else(|| PlatformError::Command("adb unavailable".to_string()))?;
            let mut ports = vec![proxy_port];
            if input.metro == Some(true) && proxy_port != 8081 {
                ports.push(8081);
            }
            for &port in &ports {
                if port < 1024 {
                    return Err(PlatformError::InvalidInput("Invalid port".to_string()));
                }
                let port_arg = format!("tcp:{port}");
                let res = if action == "android-reverse" {
                    self.run(
                        &adb,
                        &["-s", &serial, "reverse", &port_arg, &port_arg],
                        15000,
                    )
                    .await
                } else {
                    self.run(
                        &adb,
                        &["-s", &serial, "reverse", "--remove", &port_arg],
                        15000,
                    )
                    .await
                };
                if let Err(err) = res
                    && (action == "android-reverse"
                        || !REVERSE_ABSENT_RE.is_match(&err.combined_text()))
                {
                    return Err(err);
                }
            }
            let port_list = ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(" and ");
            let message = if action == "android-reverse" {
                format!(
                    "adb reverse active for port {port_list}. Set the device proxy to \
                     127.0.0.1:{proxy_port}; the app reaches this Mac through the USB tunnel. \
                     Reversals end when the device disconnects or adb restarts."
                )
            } else {
                format!("adb reverse removed for port {port_list}.")
            };
            return Ok(PerformActionResult {
                message,
                partial: None,
                devices: Some(self.list().await?),
            });
        } else if action == "android-install-ca" {
            let android_ids: Vec<&str> = android.iter().map(|a| a.id.as_str()).collect();
            let serial = require_id(&android_ids)?;
            let adb = find_adb_with_env(&*self.runner, &self.adb_env)
                .await
                .ok_or_else(|| PlatformError::Command("adb unavailable".to_string()))?;
            let cert_str = self.certificate_path.to_string_lossy().into_owned();
            self.run(
                &adb,
                &[
                    "-s",
                    &serial,
                    "push",
                    &cert_str,
                    "/sdcard/Download/streamglass-ca.cer",
                ],
                15000,
            )
            .await?;
            self.run(
                &adb,
                &[
                    "-s",
                    &serial,
                    "shell",
                    "am",
                    "start",
                    "-a",
                    "android.settings.SECURITY_SETTINGS",
                ],
                15000,
            )
            .await?;
            return Ok(PerformActionResult {
                message: "Certificate copied to Downloads. In Settings choose Install a \
                          certificate → CA certificate and select streamglass-ca.cer."
                    .to_string(),
                partial: None,
                devices: None,
            });
        } else if matches!(action, "mac-enable-proxy" | "mac-restore-proxy") {
            if !is_macos_platform(&self.platform) {
                return Err(PlatformError::InvalidInput("macOS required".to_string()));
            }
            let override_target = input
                .target
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let target = override_target.clone().or(active_network_id.clone());

            if action == "mac-enable-proxy" {
                let net_ids: Vec<&str> = network_services.iter().map(|s| s.id.as_str()).collect();
                let target = match target.as_deref() {
                    Some(t) if net_ids.contains(&t) => t.to_string(),
                    _ => {
                        return Err(PlatformError::InvalidInput(
                            "Select an available device or network service".to_string(),
                        ));
                    }
                };
                let key = format!("mac:{target}");
                let types = ["web", "secureweb"];
                if network_only {
                    let web_args = ["-getwebproxy", target.as_str()];
                    let sec_args = ["-getsecurewebproxy", target.as_str()];
                    let (web, secureweb) = tokio::join!(
                        self.run("/usr/sbin/networksetup", &web_args, 15000),
                        self.run("/usr/sbin/networksetup", &sec_args, 15000),
                    );
                    let enabled = [web?, secureweb?]
                        .into_iter()
                        .all(|text| is_streamglass_proxy_enabled(&text, proxy_port));
                    if let Some(svc) = network_services.iter_mut().find(|s| s.id == target) {
                        svc.proxy_enabled = enabled;
                    }
                }
                if !network_only {
                    (self.ensure_proxy_listening_fn)().await?;
                }
                if !state.contains_key(&key) {
                    let mut entry = Map::new();
                    for proxy_type in types {
                        let flag = format!("-get{proxy_type}proxy");
                        let text = self
                            .run("/usr/sbin/networksetup", &[&flag, &target], 15000)
                            .await?;
                        let fields = Self::parse_networksetup_fields(&text);
                        if fields
                            .get("Authenticated Proxy Enabled")
                            .map(String::as_str)
                            == Some("1")
                        {
                            return Err(PlatformError::InvalidInput(
                                "Authenticated proxies require manual configuration".to_string(),
                            ));
                        }
                        let enabled_field = fields.get("Enabled").map(String::as_str);
                        let port_field = fields.get("Port").map(String::as_str);
                        if !matches!(enabled_field, Some("Yes" | "No"))
                            || !port_field.is_some_and(|p| DIGITS_RE.is_match(p))
                        {
                            return Err(PlatformError::Command(
                                "Cannot read previous proxy configuration".to_string(),
                            ));
                        }
                        let saved = SavedProxyEndpoint {
                            enabled: enabled_field == Some("Yes"),
                            host: fields.get("Server").cloned().unwrap_or_default(),
                            port: port_field.unwrap_or("").to_string(),
                        };
                        entry.insert(proxy_type.to_string(), serde_json::to_value(saved)?);
                    }
                    state.insert(key.clone(), Value::Object(entry));
                    self.save_state_map(state.clone()).await?;
                }
                if state[&key].get("appliedPort").and_then(|v| v.as_u64())
                    != Some(proxy_port as u64)
                {
                    if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                        obj.insert("appliedPort".to_string(), Value::Number(proxy_port.into()));
                    }
                    self.save_state_map(state.clone()).await?;
                }

                let already_enabled = network_services
                    .iter()
                    .find(|s| s.id == target)
                    .is_some_and(|s| s.proxy_enabled);
                if !already_enabled {
                    let port_str = proxy_port.to_string();
                    let mut cmds = Vec::new();
                    for proxy_type in types {
                        cmds.push(vec![
                            "/usr/sbin/networksetup".to_string(),
                            format!("-set{proxy_type}proxy"),
                            target.clone(),
                            "127.0.0.1".to_string(),
                            port_str.clone(),
                        ]);
                        cmds.push(vec![
                            "/usr/sbin/networksetup".to_string(),
                            format!("-set{proxy_type}proxystate"),
                            target.clone(),
                            "on".to_string(),
                        ]);
                    }
                    self.configure_network(&cmds, false).await?;
                }
                let expected: Vec<(&str, SavedProxyEndpoint)> = types
                    .iter()
                    .map(|&t| {
                        (
                            t,
                            SavedProxyEndpoint {
                                enabled: true,
                                host: "127.0.0.1".to_string(),
                                port: proxy_port.to_string(),
                            },
                        )
                    })
                    .collect();
                self.verify_network(&target, &expected).await?;
                if !restoring {
                    self.save_intent(&MacMonitorIntent {
                        enabled: true,
                        override_target,
                    })
                    .await?;
                    if let Some(svc) = devices_service {
                        Self::schedule_monitor(svc);
                    }
                }
                {
                    let mut st = self.state.lock();
                    st.last_network = Some(target.clone());
                    st.monitor_error.clear();
                    st.monitor_permission = false;
                }
                if network_only {
                    return Ok(PerformActionResult {
                        message: "Completed".to_string(),
                        partial: None,
                        devices: None,
                    });
                }
                return Ok(PerformActionResult {
                    message: format!(
                        "Mac monitor enabled on {target} and follows network changes \
                         automatically unless an advanced override is selected. It will reconnect \
                         after app restarts. Open an app or reload a page to capture new \
                         connections."
                    ),
                    partial: None,
                    devices: Some(self.list().await?),
                });
            } else {
                self.stop_timer();
                self.save_intent(&MacMonitorIntent {
                    enabled: false,
                    override_target: None,
                })
                .await?;
                let scope = if input.only_owned {
                    RestoreScope::OnlyOwned
                } else {
                    RestoreScope::AllSaved
                };
                let failures = self
                    .restore_mac_proxies(&mut state, ProxyRestoreTrigger::Manual, scope)
                    .await;
                let joined = failures.join("\n");
                {
                    let mut st = self.state.lock();
                    st.monitor_error = joined.clone();
                    st.monitor_permission = false;
                }
                if !failures.is_empty() {
                    return Err(PlatformError::Command(format!(
                        "Monitoring is disabled. Some saved proxies still need restoration; retry \
                         Disable Mac capture. {joined}"
                    )));
                }
                return Ok(PerformActionResult {
                    message: "Mac monitor disabled; saved proxy settings restored on all \
                              monitored networks."
                        .to_string(),
                    partial: None,
                    devices: if network_only {
                        None
                    } else {
                        Some(self.list().await?)
                    },
                });
            }
        } else {
            return Err(PlatformError::InvalidInput(
                "Unknown device action".to_string(),
            ));
        }

        let message = if action == "mac-trust-ca" {
            "Certificate trusted. Enable Mac capture separately to route traffic through \
             Streamglass."
                .to_string()
        } else {
            "Completed".to_string()
        };
        Ok(PerformActionResult {
            message,
            partial: None,
            devices: Some(self.list().await?),
        })
    }

    fn stop_timer(&self) {
        if let Some(handle) = self.state.lock().timer.take() {
            handle.abort();
        }
    }

    fn schedule_monitor(core: &Arc<MacProxyCore>) {
        struct PendingTick<'a>(&'a AtomicBool);
        impl Drop for PendingTick<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        if core.suspended.load(Ordering::SeqCst) || !is_macos_platform(&core.platform) {
            return;
        }
        let mut st = core.state.lock();
        if st.timer.is_some() {
            return;
        }
        let weak = Arc::downgrade(core);
        st.timer = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(strong) = weak.upgrade() else {
                    break;
                };
                if strong
                    .monitor_tick_pending
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    continue;
                }
                // Aborting the timer while it is waiting on the action queue must release the
                // pending flag, otherwise monitoring never runs after a cancelled quit.
                let _pending = PendingTick(&strong.monitor_tick_pending);
                let _guard = strong.action_queue.lock().await;
                if let Err(err) = strong.reconcile_monitor_inner(false).await {
                    record_monitor_error(&strong.state, &err);
                }
            }
        }));
    }

    async fn reconcile_monitor_inner(&self, force: bool) -> Result<(), PlatformError> {
        if self.suspended.load(Ordering::SeqCst) {
            return Ok(());
        }
        // Another app may hold the port. Pointing the Mac at it would take the Mac offline, so
        // wait; forgetting the network makes a later check apply the proxy once it is running.
        if !(self.proxy_listening_fn)() {
            self.state.lock().last_network = None;
            return Ok(());
        }
        let Some(intent) = self.read_intent().await? else {
            return Ok(());
        };
        if !intent.enabled || !is_macos_platform(&self.platform) {
            return Ok(());
        }
        let mut network = self.networks(false).await;
        if network.active_network_id.is_none() && intent.override_target.is_none() {
            network = self.networks(true).await;
        }
        let target = intent.override_target.or(network.active_network_id);
        let Some(target) = target else {
            let mut st = self.state.lock();
            st.last_network = None;
            st.monitor_error = network.network_notice;
            st.monitor_permission = false;
            return Ok(());
        };
        if !force && self.state.lock().last_network.as_deref() == Some(target.as_str()) {
            return Ok(());
        }
        self.state.lock().last_network = Some(target.clone());
        match self
            .perform_action_inner(
                DeviceActionInput {
                    action: "mac-enable-proxy".to_string(),
                    target: Some(target),
                    ..Default::default()
                },
                ActionOrigin::BackgroundRestore,
                QueryScope::NetworkOnly,
                None,
            )
            .await
        {
            Ok(_) => {
                let mut st = self.state.lock();
                st.monitor_error.clear();
                st.monitor_permission = false;
                drop(st);
                Ok(())
            }
            Err(err) => {
                record_monitor_error(&self.state, &err);
                Err(err)
            }
        }
    }
}

impl DeviceHostBridge for MacProxyCore {
    fn adb_path(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(find_adb_with_env(&*self.runner, &self.adb_env))
    }

    fn read_state(&self) -> BoxFuture<'_, Result<Map<String, Value>, PlatformError>> {
        Box::pin(self.read_state_map())
    }

    fn save_state(&self, state: Map<String, Value>) -> BoxFuture<'_, Result<(), PlatformError>> {
        Box::pin(self.save_state_map(state))
    }

    fn perform_mac_proxy_action(
        &self,
        action: &str,
        only_owned: bool,
        network_only: bool,
    ) -> BoxFuture<'_, Result<(), PlatformError>> {
        let action = action.to_string();
        let scope = if network_only {
            QueryScope::NetworkOnly
        } else {
            QueryScope::FullList
        };
        Box::pin(async move {
            self.perform_action_inner(
                DeviceActionInput {
                    action,
                    only_owned,
                    ..Default::default()
                },
                ActionOrigin::Interactive,
                scope,
                None,
            )
            .await
            .map(|_| ())
        })
    }

    fn ensure_proxy_listening(&self) -> BoxFuture<'_, Result<(), PlatformError>> {
        Box::pin((self.ensure_proxy_listening_fn)())
    }

    fn get_lan_info(&self) -> BoxFuture<'_, Result<LanInfo, PlatformError>> {
        Box::pin((self.get_lan_info_fn)())
    }

    fn mac_monitor_enabled(&self) -> BoxFuture<'_, Result<bool, PlatformError>> {
        Box::pin(async move { Ok(self.read_intent().await?.is_some_and(|i| i.enabled)) })
    }

    fn action_queue(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.action_queue
    }
}

/// Configuration for initializing [`DeviceService`].
pub struct DeviceServiceConfig {
    pub data_dir: PathBuf,
    pub certificate_path: PathBuf,
    pub proxy_port: u16,
    pub platform: String,
    pub adb_env: AdbEnv,
    pub runner: Arc<dyn CommandRunner>,
    pub ensure_proxy_listening:
        Arc<dyn Fn() -> BoxFuture<'static, Result<(), PlatformError>> + Send + Sync>,
    /// Whether Streamglass itself is listening on the proxy port. Unlike
    /// [`Self::ensure_proxy_listening`], asking never starts it.
    pub proxy_listening: Arc<dyn Fn() -> bool + Send + Sync>,
    pub get_lan_info:
        Arc<dyn Fn() -> BoxFuture<'static, Result<LanInfo, PlatformError>> + Send + Sync>,
    pub emit_inventory: Arc<dyn Fn(DeviceInventory) + Send + Sync>,
    pub metro_prober: Arc<dyn MetroProber>,
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl fmt::Debug for DeviceServiceConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceServiceConfig")
            .field("data_dir", &self.data_dir)
            .field("certificate_path", &self.certificate_path)
            .field("proxy_port", &self.proxy_port)
            .field("platform", &self.platform)
            .field("adb_env", &self.adb_env)
            .finish()
    }
}

impl DeviceServiceConfig {
    /// Construct a default configuration targeting the current host OS.
    #[must_use]
    pub fn with_defaults(
        data_dir: PathBuf,
        certificate_path: PathBuf,
        proxy_port: u16,
        runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            data_dir,
            certificate_path,
            proxy_port,
            platform: std::env::consts::OS.to_string(),
            adb_env: AdbEnv::from_process(),
            runner,
            ensure_proxy_listening: Arc::new(|| Box::pin(async { Ok(()) })),
            proxy_listening: Arc::new(|| true),
            get_lan_info: Arc::new(|| {
                Box::pin(async {
                    Ok(LanInfo {
                        enabled: false,
                        address: None,
                        setup_url: None,
                    })
                })
            }),
            emit_inventory: Arc::new(|_| {}),
            metro_prober: Arc::new(DefaultMetroProber),
            now_ms: Arc::new(|| chrono::Utc::now().timestamp_millis()),
        }
    }
}

/// Top-level device & proxy orchestration service (`createDeviceService` 1-to-1 port).
#[derive(Clone)]
pub struct DeviceService {
    core: Arc<MacProxyCore>,
    pub setup: DeviceSetupService,
}

impl fmt::Debug for DeviceService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceService")
            .field("core", &self.core)
            .field("setup", &self.setup)
            .finish()
    }
}

impl DeviceService {
    /// Validate configuration and construct a [`DeviceService`].
    pub fn try_new(cfg: DeviceServiceConfig) -> Result<Self, PlatformError> {
        if cfg.proxy_port < 1024 {
            return Err(PlatformError::InvalidInput(
                "Invalid proxy port".to_string(),
            ));
        }
        if !cfg.certificate_path.is_absolute() {
            return Err(PlatformError::InvalidInput(
                "Public certificate path must be absolute".to_string(),
            ));
        }
        let shared_port = Arc::new(AtomicU16::new(cfg.proxy_port));
        let core = Arc::new(MacProxyCore {
            data_dir: cfg.data_dir.clone(),
            certificate_path: cfg.certificate_path.clone(),
            proxy_port: Arc::clone(&shared_port),
            platform: cfg.platform,
            adb_env: cfg.adb_env,
            runner: Arc::clone(&cfg.runner),
            ensure_proxy_listening_fn: cfg.ensure_proxy_listening,
            proxy_listening_fn: cfg.proxy_listening,
            get_lan_info_fn: cfg.get_lan_info,
            action_queue: Arc::new(tokio::sync::Mutex::new(())),
            state: Mutex::new(MacCoreState {
                monitor_error: String::new(),
                monitor_permission: false,
                network_cache: None,
                observed_network: None,
                admin_membership: None,
                last_network: None,
                timer: None,
            }),
            suspended: AtomicBool::new(false),
            monitor_tick_pending: AtomicBool::new(false),
        });
        let setup = DeviceSetupService::new(
            cfg.data_dir,
            cfg.certificate_path,
            cfg.proxy_port,
            cfg.runner,
            Arc::clone(&core) as Arc<dyn DeviceHostBridge>,
            cfg.metro_prober,
            cfg.emit_inventory,
            cfg.now_ms,
        );
        Ok(Self { core, setup })
    }

    /// Update the runtime proxy port across both macOS monitor and per-device setup services.
    pub fn set_proxy_port(&self, port: u16) {
        if port >= 1024 {
            self.core.proxy_port.store(port, Ordering::Release);
            self.core.state.lock().last_network = None;
            self.setup.set_proxy_port(port);
        }
    }

    /// List simulators, legacy ADB devices, macOS network services, and monitor status.
    pub async fn list(&self) -> Result<DeviceListResponse, PlatformError> {
        self.core.list().await
    }

    /// Return current macOS network service and monitor status without running `simctl` or `adb`.
    pub async fn monitor_status(&self) -> Result<MonitorStatusResponse, PlatformError> {
        let (intent, state) = tokio::join!(self.core.read_intent(), self.core.read_state_map());
        let intent = intent?;
        let state = state?;
        let (obs, monitor_error) = {
            let guard = self.core.state.lock();
            (
                guard
                    .observed_network
                    .clone()
                    .unwrap_or(NetworkObservation {
                        network_services: Vec::new(),
                        active_network_id: None,
                        network_notice: String::new(),
                    }),
                guard.monitor_error.clone(),
            )
        };
        Ok(MonitorStatusResponse {
            network_services: obs.network_services,
            active_network_id: obs.active_network_id,
            network_notice: obs.network_notice,
            monitor_enabled: intent.as_ref().is_some_and(|i| i.enabled),
            monitor_override: intent.and_then(|i| i.override_target),
            monitor_error,
            saved_proxy_targets: state.keys().cloned().collect(),
        })
    }

    /// Restore macOS proxy monitor and device setup watchers on startup or recovery.
    pub async fn restore_monitor(&self, start_listener: bool) -> Result<(), PlatformError> {
        self.core.suspended.store(false, Ordering::SeqCst);
        self.setup.start().await?;
        let _guard = self.core.action_queue.lock().await;
        let intent = match self.core.read_intent().await? {
            Some(intent) => intent,
            None => {
                let state = self.core.read_state_map().await?;
                if !state.keys().any(|k| k.starts_with("mac:")) {
                    return Ok(());
                }
                let inventory = self.core.list().await?;
                if !inventory
                    .network_services
                    .iter()
                    .any(|item| item.can_restore && item.proxy_enabled)
                {
                    return Ok(());
                }
                MacMonitorIntent {
                    enabled: true,
                    override_target: None,
                }
            }
        };
        self.core.save_intent(&intent).await?;
        if !intent.enabled {
            return Ok(());
        }
        MacProxyCore::schedule_monitor(&self.core);
        let res = async {
            if start_listener {
                (self.core.ensure_proxy_listening_fn)().await?;
            }
            self.core.reconcile_monitor_inner(true).await
        }
        .await;
        if let Err(ref err) = res {
            record_monitor_error(&self.core.state, err);
        }
        res
    }

    /// Reconcile the active macOS network proxy against the persisted monitor intent.
    pub async fn reconcile_monitor(&self, force: bool) -> Result<(), PlatformError> {
        let _guard = self.core.action_queue.lock().await;
        self.core.reconcile_monitor_inner(force).await
    }

    /// Revert Streamglass-owned device and Mac proxy settings cleanly before exit.
    pub async fn prepare_quit(&self) -> Result<QuitPrepareResult, PlatformError> {
        self.core.suspended.store(true, Ordering::SeqCst);
        self.core.stop_timer();
        let _guard = self.core.action_queue.lock().await;
        // Queued work that ran while waiting for the lock may have resumed monitoring.
        self.core.suspended.store(true, Ordering::SeqCst);
        self.core.stop_timer();
        // The Mac goes first: a slow or failing Android device must not leave it offline.
        let mut state = self.core.read_state_map().await?;
        let mac_errors = if is_macos_platform(&self.core.platform) {
            self.core
                .restore_mac_proxies(
                    &mut state,
                    ProxyRestoreTrigger::Automatic,
                    RestoreScope::OnlyOwned,
                )
                .await
        } else {
            Vec::new()
        };
        let mut errors = mac_errors.clone();
        let mut deferred: HashSet<String> = HashSet::new();
        match self.setup.prepare_quit_locked().await {
            Ok(result) => {
                if !result.ok {
                    errors.push(result.message);
                }
                deferred.extend(result.deferred_targets.unwrap_or_default());
            }
            Err(err) => errors.push(err.to_string()),
        }
        {
            let mut st = self.core.state.lock();
            st.monitor_error = errors.join("\n");
            st.monitor_permission = false;
        }

        let mut remaining = self.core.read_state_map().await?;
        if mac_errors.is_empty() && !remaining.keys().any(|k| k.starts_with("mac:")) {
            let simulators: Vec<String> = remaining
                .keys()
                .filter(|k| k.starts_with("ios-simulator:"))
                .cloned()
                .collect();
            if !simulators.is_empty() {
                for key in simulators {
                    remaining.remove(&key);
                }
                self.core.save_state_map(remaining).await?;
                remaining = self.core.read_state_map().await?;
            }
        }
        let remaining_proxy_targets = remaining
            .keys()
            .filter(|k| !deferred.contains(*k))
            .cloned()
            .collect();
        Ok(QuitPrepareResult {
            remaining_proxy_targets,
            errors,
        })
    }

    /// Alias for [`Self::prepare_quit`] releasing Streamglass-owned system proxy overrides.
    pub async fn release_system_proxy(&self) -> Result<QuitPrepareResult, PlatformError> {
        self.prepare_quit().await
    }

    /// Suspend monitors, abort background timers, and drain any in-flight queue work.
    pub async fn dispose(&self) {
        self.core.suspended.store(true, Ordering::SeqCst);
        self.core.stop_timer();
        self.setup.dispose();
        let _guard = self.core.action_queue.lock().await;
    }

    /// Execute a named device or system-proxy action (such as `mac-enable-proxy` or
    /// `android-reverse`).
    pub async fn perform(
        &self,
        input: DeviceActionInput,
    ) -> Result<PerformActionResult, PlatformError> {
        if input.action == "android-enable-proxy" {
            let id = input.target.unwrap_or_default();
            let result = self
                .setup
                .connect(DeviceConnectRequest {
                    platform: DevicePlatform::Android,
                    id,
                    metro: input.metro,
                })
                .await?;
            if !result.ok {
                return Err(PlatformError::Command(result.message));
            }
            return Ok(PerformActionResult {
                message: result.message,
                partial: None,
                devices: Some(self.list().await?),
            });
        }
        if input.action == "android-restore-proxy" {
            let id = input.target.unwrap_or_default();
            let result = self
                .setup
                .disconnect(DeviceConnectRequest {
                    platform: DevicePlatform::Android,
                    id,
                    metro: None,
                })
                .await?;
            return Ok(PerformActionResult {
                message: result.message,
                partial: None,
                devices: Some(self.list().await?),
            });
        }

        let _guard = self.core.action_queue.lock().await;
        match self
            .core
            .perform_action_inner(
                input,
                ActionOrigin::Interactive,
                QueryScope::FullList,
                Some(&self.core),
            )
            .await
        {
            Ok(res) => Ok(res),
            Err(err) => {
                record_monitor_error(&self.core.state, &err);
                Err(err)
            }
        }
    }
}
