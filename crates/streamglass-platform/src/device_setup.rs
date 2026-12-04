//! Per-device connect/disconnect/revert, Android system-CA install, `adb reverse`,
//! restore journal (`device-proxy-state.json`), options, and watcher (`device-setup.mjs` 1-to-1
//! port).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::task::JoinHandle;

use crate::adb_pairing::{self, AdbPairingManager, PairingStartResult, PairingState};
use crate::cert;
use crate::device_inventory::{
    self, AdbDeviceState, AndroidDevice, AndroidKind, AndroidTransport, MetroProber,
};
use crate::runner::{self, CommandRunner, PlatformError};

pub use crate::runner::BoxFuture;

const PROXY_KEYS: [&str; 4] = [
    "http_proxy",
    "global_http_proxy_host",
    "global_http_proxy_port",
    "global_http_proxy_exclusion_list",
];

static HASH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9a-f]{8}$").expect("valid hash regex"));
static EMULATOR_SERIAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^emulator-\d+$").expect("valid emulator serial regex"));
static UNROOTABLE_MSG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)cannot|not allowed|production builds|denied").expect("valid unrootable regex")
});
static UNINTERESTING_ID_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(unknown|null|0+)$").expect("valid id filter regex"));
static CERT_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^streamglass-ca-[0-9a-f]{8}\.crt$").expect("valid cert filename regex")
});
static GLOBAL_PROXY_DUMPSYS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*Global proxy:\s*\[([^\]]+)\]\s+(\d+)\b")
        .expect("valid dumpsys global proxy regex")
});
static TLS_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\._adb-tls-connect\._tcp\.?$").expect("valid tls suffix regex"));
static TCP_PORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^tcp:\d+$").expect("valid tcp port regex"));
static REVERSE_TARGET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z]+:[\w./-]+$").expect("valid reverse target regex"));

/// LAN sharing status exposed to setup UI and device inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanInfo {
    pub enabled: bool,
    pub address: Option<String>,
    pub setup_url: Option<String>,
}

/// Metro bundler reverse-forwarding mode for device connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetroMode {
    Auto,
    Always,
    Off,
}

/// Persisted user preferences for automated device setup and teardown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSetupOptions {
    pub reapply: bool,
    pub revert_on_quit: bool,
    pub auto_connect: bool,
    pub metro_mode: MetroMode,
}

impl Default for DeviceSetupOptions {
    fn default() -> Self {
        Self {
            reapply: true,
            revert_on_quit: true,
            auto_connect: false,
            metro_mode: MetroMode::Auto,
        }
    }
}

/// Partial update patch for [`DeviceSetupOptions`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSetupOptionsPatch {
    pub reapply: Option<bool>,
    pub revert_on_quit: Option<bool>,
    pub auto_connect: Option<bool>,
    pub metro_mode: Option<MetroMode>,
}

/// Target mobile device platform for connect/disconnect requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DevicePlatform {
    Android,
    IosSimulator,
}

/// Connect/disconnect request identifying a target device and optional Metro override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceConnectRequest {
    pub platform: DevicePlatform,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metro: Option<bool>,
}

/// Proxy step status within a [`DeviceConnection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyStepStatus {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// Certificate step status within a [`DeviceConnection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CertStepStatus {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Metro bundler tunnel step status within a [`DeviceConnection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetroStepStatus {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Per-device setup state tracking proxy, certificate, and Metro status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceConnection {
    pub proxy: ProxyStepStatus,
    pub cert: CertStepStatus,
    pub metro: MetroStepStatus,
    pub connected_at: i64,
}

/// Booted iOS simulator discovered via `xcrun simctl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootedSimulator {
    pub udid: String,
    pub name: String,
    pub state: String,
    pub runtime: String,
    pub connection: Option<DeviceConnection>,
}

/// Metro bundler status and configured setup mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MetroInfo {
    pub running: bool,
    pub port: u16,
    pub mode: MetroMode,
}

/// LAN sharing and active proxy port summary included in [`DeviceInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanSummary {
    pub enabled: bool,
    pub address: Option<String>,
    pub setup_url: Option<String>,
    pub proxy_port: u16,
}

/// Public subset of [`DeviceSetupOptions`] included in [`DeviceInventory`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicOptionsSummary {
    pub reapply: bool,
    pub revert_on_quit: bool,
    pub auto_connect: bool,
}

/// Complete live snapshot of connected devices, simulators, Metro, LAN, and pairing state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInventory {
    pub adb_available: bool,
    pub simctl_available: bool,
    pub android: Vec<AndroidDevice>,
    pub ios_simulators: Vec<BootedSimulator>,
    pub metro: MetroInfo,
    pub lan: LanSummary,
    pub options: PublicOptionsSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing: Option<PairingState>,
}

/// Outcome returned by [`DeviceSetupService::connect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResult {
    pub ok: bool,
    pub connection: DeviceConnection,
    pub message: String,
    pub inventory: DeviceInventory,
}

/// Outcome returned by [`DeviceSetupService::disconnect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisconnectResult {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory: Option<DeviceInventory>,
}

/// Outcome returned by [`DeviceSetupService::reboot_simulator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RebootSimulatorResult {
    pub message: String,
    pub inventory: DeviceInventory,
}

/// Outcome returned by [`DeviceSetupService::revert_all`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevertAllResult {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_targets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory: Option<DeviceInventory>,
}

/// Operation mode for [`system_ca_script`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemCaAction {
    Install,
    Revert,
}

/// Generate the idempotent POSIX shell script to install or revert the Android system CA overlay.
pub fn system_ca_script(
    hash: &str,
    api_level: u32,
    action: SystemCaAction,
) -> Result<String, PlatformError> {
    if !HASH_RE.is_match(hash) {
        return Err(PlatformError::InvalidInput(
            "Invalid certificate hash".to_string(),
        ));
    }
    let revert = action == SystemCaAction::Revert;
    let dir = format!("/data/local/tmp/streamglass-ca-{hash}");
    let inner = if revert {
        let pattern = runner::shell_quote(&format!(
            "streamglass-ca-{hash} /apex/com.android.conscrypt/cacerts "
        ));
        format!(
            "if grep -q {pattern} /proc/self/mountinfo; then \
             umount /apex/com.android.conscrypt/cacerts; fi"
        )
    } else {
        let pattern = runner::shell_quote(&format!(
            "streamglass-ca-{hash} /apex/com.android.conscrypt/cacerts "
        ));
        format!(
            "if ! grep -q {pattern} /proc/self/mountinfo; then \
             mount --bind {dir} /apex/com.android.conscrypt/cacerts; fi"
        )
    };
    let namespaces = format!(
        "FAILED=0; for PID in 1 $(pidof zygote zygote64 || true); do \
         nsenter --mount=/proc/$PID/ns/mnt -- sh -c {} || FAILED=1; done; [ $FAILED = 0 ]",
        runner::shell_quote(&inner)
    );
    if revert {
        let ns_line = if api_level >= 34 {
            format!("{namespaces}\n")
        } else {
            String::new()
        };
        return Ok(format!(
            "set -e\n{ns_line}if grep -q 'streamglass-ca-{hash} /system/etc/security/cacerts ' \
             /proc/mounts; then umount /system/etc/security/cacerts; fi"
        ));
    }
    let apex_copy = if api_level >= 34 {
        format!("cp -a /apex/com.android.conscrypt/cacerts/. {dir}/\n")
    } else {
        String::new()
    };
    let ns_suffix = if api_level >= 34 {
        namespaces
    } else {
        String::new()
    };
    Ok(format!(
        "set -eu\n\
if ! grep -q 'streamglass-ca-{hash} /system/etc/security/cacerts ' /proc/mounts; then\n\
mkdir -p {dir}\n\
cp -a /system/etc/security/cacerts/. {dir}/\n\
{apex_copy}cp /data/local/tmp/streamglass-{hash}.0 {dir}/{hash}.0\n\
chown -R 0:0 {dir}\n\
chmod 755 {dir}\n\
chmod 644 {dir}/*\n\
chcon -R u:object_r:system_file:s0 {dir}\n\
mount -t tmpfs -o mode=0755 streamglass-ca-{hash} /system/etc/security/cacerts\n\
cp -a {dir}/. /system/etc/security/cacerts/\n\
chown 0:0 /system/etc/security/cacerts\n\
chmod 755 /system/etc/security/cacerts\n\
chcon u:object_r:system_file:s0 /system/etc/security/cacerts\n\
fi\n\
{ns_suffix}"
    ))
}

fn has_no_proxy(snapshot: &Map<String, Value>) -> bool {
    let val = |k: &str| snapshot.get(k).and_then(|v| v.as_str());
    matches!(val("http_proxy"), None | Some(":0" | "" | "null"))
        && matches!(val("global_http_proxy_host"), None | Some("" | "null"))
        && matches!(
            val("global_http_proxy_port"),
            None | Some("0" | "" | "null")
        )
        && matches!(
            val("global_http_proxy_exclusion_list"),
            None | Some("" | "null")
        )
}

/// Bridge implemented by `MacProxyCore` so [`DeviceSetupService`] can mutate Mac proxies and
/// state using the shared FIFO queue without circular `Arc` references.
pub trait DeviceHostBridge: Send + Sync {
    /// Locate the host `adb` binary if installed.
    fn adb_path(&self) -> BoxFuture<'_, Option<String>>;
    /// Read the persisted `device-proxy-state.json` map.
    fn read_state(&self) -> BoxFuture<'_, Result<Map<String, Value>, PlatformError>>;
    /// Persist `state` to `device-proxy-state.json`.
    fn save_state(&self, state: Map<String, Value>) -> BoxFuture<'_, Result<(), PlatformError>>;
    /// Run a macOS proxy action (`mac-enable-proxy` / `mac-restore-proxy`).
    fn perform_mac_proxy_action(
        &self,
        action: &str,
        only_owned: bool,
        network_only: bool,
    ) -> BoxFuture<'_, Result<(), PlatformError>>;
    /// Ensure the local Streamglass proxy listener is running.
    fn ensure_proxy_listening(&self) -> BoxFuture<'_, Result<(), PlatformError>>;
    /// Return current LAN sharing summary for setup instructions.
    fn get_lan_info(&self) -> BoxFuture<'_, Result<LanInfo, PlatformError>>;
    /// Return true if macOS system proxy monitoring is enabled.
    fn mac_monitor_enabled(&self) -> BoxFuture<'_, Result<bool, PlatformError>>;
    /// Return the shared FIFO mutex serializing device/network mutations.
    fn action_queue(&self) -> &Arc<tokio::sync::Mutex<()>>;
}

#[derive(Debug, Clone)]
struct CachedDeviceInfo {
    time_ms: i64,
    device: AndroidDevice,
    hardware_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SystemCaRecord {
    hash: String,
    api_level: u32,
    boot_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AndroidSetupRecord {
    #[serde(default)]
    reverses: Vec<u16>,
    api_level: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hardware_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    transport: Option<AndroidTransport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    desired: Option<DeviceConnectRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_value: Option<String>,
    #[serde(default = "default_true")]
    proxy_managed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    was_root: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_ca: Option<SystemCaRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    connection: Option<DeviceConnection>,
}

fn default_true() -> bool {
    true
}

struct SetupInner {
    connections: HashMap<String, DeviceConnection>,
    cache: HashMap<String, CachedDeviceInfo>,
    retries: HashMap<String, u32>,
    inflight: HashSet<String>,
    previous: HashSet<String>,
    options: Option<DeviceSetupOptions>,
    watching: bool,
    has_desired: bool,
    pairing_state: Option<PairingState>,
    timer: Option<JoinHandle<()>>,
    deadline_ms: Option<i64>,
}

/// Manages Android/iOS-simulator proxy/CA/Metro setup, restore journal, options, and watcher.
#[derive(Clone)]
pub struct DeviceSetupService {
    options_path: PathBuf,
    certificate_path: PathBuf,
    proxy_port: Arc<AtomicU16>,
    runner: Arc<dyn CommandRunner>,
    host: Arc<dyn DeviceHostBridge>,
    metro_prober: Arc<dyn MetroProber>,
    emit: Arc<dyn Fn(DeviceInventory) + Send + Sync>,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    inner: Arc<Mutex<SetupInner>>,
    stopped: Arc<AtomicBool>,
    ticking: Arc<AtomicBool>,
    revert_generation: Arc<AtomicU64>,
    pairing: AdbPairingManager,
}

impl fmt::Debug for DeviceSetupService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceSetupService")
            .field("options_path", &self.options_path)
            .field("certificate_path", &self.certificate_path)
            .field("proxy_port", &self.proxy_port())
            .field("stopped", &self.stopped.load(Ordering::Relaxed))
            .finish()
    }
}

impl DeviceSetupService {
    /// Create a [`DeviceSetupService`] managing device connections and restore journals.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        data_dir: PathBuf,
        certificate_path: PathBuf,
        proxy_port: u16,
        runner: Arc<dyn CommandRunner>,
        host: Arc<dyn DeviceHostBridge>,
        metro_prober: Arc<dyn MetroProber>,
        emit: Arc<dyn Fn(DeviceInventory) + Send + Sync>,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        let options_path = data_dir.join("device-setup-options.json");
        let inner = Arc::new(Mutex::new(SetupInner {
            connections: HashMap::new(),
            cache: HashMap::new(),
            retries: HashMap::new(),
            inflight: HashSet::new(),
            previous: HashSet::new(),
            options: None,
            watching: false,
            has_desired: false,
            pairing_state: None,
            timer: None,
            deadline_ms: None,
        }));

        let inner_for_pairing = Arc::clone(&inner);
        let adb_runner = Arc::clone(&host);
        let pairing = AdbPairingManager::with_clock(
            Arc::clone(&runner),
            Arc::new(move || {
                let h = Arc::clone(&adb_runner);
                Box::pin(async move { h.adb_path().await })
            }),
            Arc::new(move |state| {
                inner_for_pairing.lock().pairing_state = Some(state);
            }),
            Arc::clone(&now_ms),
            Duration::from_millis(1500),
        );

        Self {
            options_path,
            certificate_path,
            proxy_port: Arc::new(AtomicU16::new(proxy_port)),
            runner,
            host,
            metro_prober,
            emit,
            now_ms,
            inner,
            stopped: Arc::new(AtomicBool::new(false)),
            ticking: Arc::new(AtomicBool::new(false)),
            revert_generation: Arc::new(AtomicU64::new(0)),
            pairing,
        }
    }

    /// Return the current proxy port used for device setup operations.
    #[must_use]
    pub fn proxy_port(&self) -> u16 {
        self.proxy_port.load(Ordering::Acquire)
    }

    /// Update the runtime proxy port used by subsequent connect and inventory calls.
    pub fn set_proxy_port(&self, port: u16) {
        if port >= 1024 {
            self.proxy_port.store(port, Ordering::Release);
        }
    }

    async fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
    ) -> Result<String, PlatformError> {
        let effective_ms = match self.inner.lock().deadline_ms {
            Some(deadline) => {
                let remaining = deadline - (self.now_ms)();
                if remaining <= 0 {
                    return Err(PlatformError::Timeout(
                        "Device restoration timed out; saved configuration retained".to_string(),
                    ));
                }
                timeout_ms.min(remaining as u64)
            }
            None => timeout_ms,
        };
        runner::run_trimmed(
            &*self.runner,
            program,
            args,
            Duration::from_millis(effective_ms),
        )
        .await
    }

    async fn optional(&self, program: &str, args: &[&str], timeout_ms: u64) -> Option<String> {
        self.run(program, args, timeout_ms).await.ok()
    }

    async fn load_options(&self) -> Result<DeviceSetupOptions, PlatformError> {
        if let Some(opts) = self.inner.lock().options.clone() {
            return Ok(opts);
        }
        let loaded = match tokio::fs::read_to_string(&self.options_path).await {
            Ok(text) => {
                let raw: Value = serde_json::from_str(&text)?;
                let mut opts = DeviceSetupOptions::default();
                if let Some(obj) = raw.as_object() {
                    if let Some(v) = obj.get("reapply").and_then(|v| v.as_bool()) {
                        opts.reapply = v;
                    }
                    if let Some(v) = obj.get("revertOnQuit").and_then(|v| v.as_bool()) {
                        opts.revert_on_quit = v;
                    }
                    if let Some(v) = obj.get("autoConnect").and_then(|v| v.as_bool()) {
                        opts.auto_connect = v;
                    }
                    if let Some(v) = obj.get("metroMode").and_then(|v| v.as_str()) {
                        opts.metro_mode = match v {
                            "always" => MetroMode::Always,
                            "off" => MetroMode::Off,
                            _ => MetroMode::Auto,
                        };
                    }
                }
                opts
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DeviceSetupOptions::default(),
            Err(e) => return Err(e.into()),
        };
        self.inner.lock().options = Some(loaded.clone());
        Ok(loaded)
    }

    fn key_of(platform: DevicePlatform, id: &str) -> String {
        let p = match platform {
            DevicePlatform::Android => "android",
            DevicePlatform::IosSimulator => "ios-simulator",
        };
        format!("{p}:{id}")
    }

    fn hardware_id(&self, serial: &str) -> Option<String> {
        self.inner
            .lock()
            .cache
            .get(serial)
            .and_then(|c| c.hardware_id.clone())
    }

    fn parse_setup(val: &Value) -> Option<AndroidSetupRecord> {
        val.get("setup")
            .and_then(|s| AndroidSetupRecord::deserialize(s).ok())
    }

    async fn android_restore_routes(
        &self,
        adb: Option<&str>,
        state: &Map<String, Value>,
        devices: &[AndroidDevice],
    ) -> HashMap<String, String> {
        let online: Vec<&AndroidDevice> = devices
            .iter()
            .filter(|d| d.state == AdbDeviceState::Device)
            .collect();
        let saved: Vec<&String> = state.keys().filter(|k| k.starts_with("android:")).collect();
        let mut routes: HashMap<String, String> = HashMap::new();

        for key in &saved {
            let id = &key["android:".len()..];
            let setup = Self::parse_setup(&state[*key]);
            let identity = setup.as_ref().and_then(|s| s.hardware_id.as_deref());
            if let Some(exact) = online.iter().find(|d| {
                d.serial == id
                    && identity.is_none_or(|ident| self.hardware_id(id).as_deref() == Some(ident))
            }) {
                routes.insert((*key).clone(), exact.serial.clone());
            }
        }

        let used_serials =
            |r: &HashMap<String, String>| -> HashSet<String> { r.values().cloned().collect() };

        for key in &saved {
            if routes.contains_key(*key) {
                continue;
            }
            let setup = Self::parse_setup(&state[*key]);
            let Some(identity) = setup.as_ref().and_then(|s| s.hardware_id.as_deref()) else {
                continue;
            };
            let used = used_serials(&routes);
            let same_phone: Vec<&&AndroidDevice> = online
                .iter()
                .filter(|d| {
                    !used.contains(&d.serial)
                        && d.kind == AndroidKind::Physical
                        && self.hardware_id(&d.serial).as_deref() == Some(identity)
                })
                .collect();
            if let Some(matched) = same_phone
                .iter()
                .find(|d| d.transport == AndroidTransport::Usb)
                .or_else(|| same_phone.first())
            {
                routes.insert((*key).clone(), matched.serial.clone());
            }
        }

        // Legacy Wi-Fi journals with no hardware identity: recover only a unique journal/phone pair
        // where the phone is still using that exact Streamglass proxy.
        let legacy: Vec<&String> = saved
            .iter()
            .copied()
            .filter(|key| {
                if routes.contains_key(*key) {
                    return false;
                }
                let Some(setup) = Self::parse_setup(&state[*key]) else {
                    return false;
                };
                setup.hardware_id.is_none()
                    && setup.transport == Some(AndroidTransport::Wifi)
                    && setup.proxy_value.is_some()
            })
            .collect();

        let used = used_serials(&routes);
        let candidates: Vec<&&AndroidDevice> = online
            .iter()
            .filter(|d| {
                !used.contains(&d.serial)
                    && d.kind == AndroidKind::Physical
                    && d.transport != AndroidTransport::Wifi
            })
            .collect();

        if let Some(adb) = adb
            && !legacy.is_empty()
            && !candidates.is_empty()
        {
            let mut current = Vec::with_capacity(candidates.len());
            for device in candidates {
                let proxy = self
                    .optional(
                        adb,
                        &[
                            "-s",
                            &device.serial,
                            "shell",
                            "settings",
                            "get",
                            "global",
                            "http_proxy",
                        ],
                        15000,
                    )
                    .await;
                current.push((device.serial.clone(), proxy));
            }
            for (serial, proxy) in &current {
                let Some(proxy_val) = proxy else {
                    continue;
                };
                let matches: Vec<&&String> = legacy
                    .iter()
                    .filter(|key| {
                        Self::parse_setup(&state[**key])
                            .and_then(|s| s.proxy_value)
                            .as_deref()
                            == Some(proxy_val.as_str())
                    })
                    .collect();
                let same_proxy_count = current
                    .iter()
                    .filter(|(_, v)| v.as_deref() == Some(proxy_val.as_str()))
                    .count();
                if matches.len() == 1 && same_proxy_count == 1 {
                    routes.insert((*matches[0]).clone(), serial.clone());
                }
            }
        }

        routes
    }

    /// Query online Android devices, booted iOS simulators, Metro status, LAN info, and options.
    pub async fn inventory(&self) -> Result<DeviceInventory, PlatformError> {
        let opts = self.load_options().await?;
        let adb = self.host.adb_path().await;
        let saved_state = self.host.read_state().await?;

        let (android_text, ios_text, running, lan) = tokio::join!(
            async {
                match adb.as_deref() {
                    Some(bin) => self.optional(bin, &["devices", "-l"], 15000).await,
                    None => None,
                }
            },
            self.optional(
                "/usr/bin/xcrun",
                &["simctl", "list", "devices", "booted", "-j"],
                15000,
            ),
            self.metro_prober.probe(),
            self.host.get_lan_info(),
        );
        let lan = lan.unwrap_or(LanInfo {
            enabled: false,
            address: None,
            setup_url: None,
        });

        let rows = device_inventory::parse_adb_devices(android_text.as_deref().unwrap_or(""));
        let active: HashSet<String> = rows
            .iter()
            .filter(|r| r.state == AdbDeviceState::Device)
            .map(|r| r.serial.clone())
            .collect();

        {
            let mut guard = self.inner.lock();
            guard.cache.retain(|serial, _| active.contains(serial));
        }

        let mut android = Vec::with_capacity(rows.len());
        for row in rows {
            let cached = self.inner.lock().cache.get(&row.serial).cloned();
            let now = (self.now_ms)();
            let info = if row.state == AdbDeviceState::Device
                && cached.as_ref().is_none_or(|c| now - c.time_ms > 60_000)
            {
                let props_text = match adb.as_deref() {
                    Some(bin) => self
                        .optional(bin, &["-s", &row.serial, "shell", "getprop"], 15000)
                        .await
                        .unwrap_or_default(),
                    None => String::new(),
                };
                let props = device_inventory::parse_getprop(&props_text);
                let base_device = device_inventory::classify_android(&row, &props, None);
                let avd_raw = if base_device.kind == AndroidKind::Emulator {
                    match adb.as_deref() {
                        Some(bin) => {
                            self.optional(bin, &["-s", &row.serial, "emu", "avd", "name"], 15000)
                                .await
                        }
                        None => None,
                    }
                } else {
                    None
                };
                let avd_name = avd_raw.as_deref().and_then(|s| {
                    s.lines()
                        .map(|l| l.trim_end_matches('\r'))
                        .find(|l| !l.is_empty() && *l != "OK")
                });
                let identity = [
                    props.get("ro.serialno").map(String::as_str),
                    props.get("ro.boot.serialno").map(String::as_str),
                    (base_device.transport == AndroidTransport::Usb).then_some(row.serial.as_str()),
                ]
                .into_iter()
                .flatten()
                .find(|v| device_inventory::valid_serial(v) && !UNINTERESTING_ID_RE.is_match(v))
                .map(str::to_string);

                let new_info = CachedDeviceInfo {
                    time_ms: (self.now_ms)(),
                    device: device_inventory::classify_android(&row, &props, avd_name),
                    hardware_id: if base_device.kind == AndroidKind::Physical {
                        identity
                    } else {
                        None
                    },
                };
                self.inner
                    .lock()
                    .cache
                    .insert(row.serial.clone(), new_info.clone());
                Some(new_info)
            } else {
                cached
            };

            let mut dev = info
                .map(|i| i.device)
                .unwrap_or_else(|| device_inventory::classify_android(&row, &HashMap::new(), None));
            dev.state = row.state;
            android.push(dev);
        }

        let routes = self
            .android_restore_routes(adb.as_deref(), &saved_state, &android)
            .await;
        let saved_by_serial: HashMap<String, String> =
            routes.into_iter().map(|(k, s)| (s, k)).collect();

        {
            let guard = self.inner.lock();
            for device in &mut android {
                let key = saved_by_serial.get(&device.serial);
                device.saved_proxy_id = key.map(|k| k["android:".len()..].to_string());
                device.has_saved_global_proxy = Some(key.is_some_and(|k| {
                    Self::parse_setup(&saved_state[k]).is_none_or(|s| s.proxy_managed)
                }));
                device.connection = key.and_then(|k| {
                    guard
                        .connections
                        .get(k)
                        .and_then(|c| serde_json::to_value(c).ok())
                        .or_else(|| {
                            Self::parse_setup(&saved_state[k])
                                .and_then(|s| s.connection)
                                .and_then(|c| serde_json::to_value(c).ok())
                        })
                });
            }
        }

        if let Some(bin) = adb.as_deref()
            && android
                .iter()
                .any(|d| d.transport == AndroidTransport::Wifi && d.address.is_none())
        {
            let services = self
                .optional(bin, &["mdns", "services"], 15000)
                .await
                .unwrap_or_default();
            for device in &mut android {
                if device.transport == AndroidTransport::Wifi && device.address.is_none() {
                    let name = TLS_SUFFIX_RE.replace(&device.serial, "");
                    if let Some(found) =
                        adb_pairing::parse_mdns(&services, "_adb-tls-connect._tcp", Some(&name))
                            .into_iter()
                            .next()
                    {
                        device.address = device_inventory::endpoint_host(&found.address);
                    }
                }
            }
        }

        let mut simctl_available = ios_text.is_some();
        let mut ios_simulators = Vec::new();
        if let Some(text) = ios_text {
            match serde_json::from_str::<Value>(&text) {
                Ok(val) => {
                    if let Some(devices_obj) = val.get("devices").and_then(|d| d.as_object()) {
                        let guard = self.inner.lock();
                        for (runtime, list) in devices_obj {
                            let Some(arr) = list.as_array() else {
                                continue;
                            };
                            for item in arr {
                                let state_str =
                                    item.get("state").and_then(|v| v.as_str()).unwrap_or("");
                                if state_str != "Booted" {
                                    continue;
                                }
                                let udid = item
                                    .get("udid")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let name = item
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let conn = guard
                                    .connections
                                    .get(&Self::key_of(DevicePlatform::IosSimulator, &udid))
                                    .cloned();
                                ios_simulators.push(BootedSimulator {
                                    udid,
                                    name,
                                    state: state_str.to_string(),
                                    runtime: runtime.clone(),
                                    connection: conn,
                                });
                            }
                        }
                    }
                }
                Err(_) => simctl_available = false,
            }
        }

        let pairing = self.inner.lock().pairing_state.clone();
        Ok(DeviceInventory {
            adb_available: adb.is_some(),
            simctl_available,
            android,
            ios_simulators,
            metro: MetroInfo {
                running,
                port: 8081,
                mode: opts.metro_mode,
            },
            lan: LanSummary {
                enabled: lan.enabled,
                address: lan.address,
                setup_url: lan.setup_url,
                proxy_port: self.proxy_port(),
            },
            options: PublicOptionsSummary {
                reapply: opts.reapply,
                revert_on_quit: opts.revert_on_quit,
                auto_connect: opts.auto_connect,
            },
            pairing,
        })
    }

    async fn publish(&self) -> Result<DeviceInventory, PlatformError> {
        let inv = self.inventory().await?;
        (self.emit)(inv.clone());
        Ok(inv)
    }

    fn validate(req: &DeviceConnectRequest) -> Result<(), PlatformError> {
        if !device_inventory::valid_serial(&req.id) {
            return Err(PlatformError::InvalidInput("Invalid device".to_string()));
        }
        Ok(())
    }

    async fn public_cert(&self) -> Result<String, PlatformError> {
        let pem = tokio::fs::read_to_string(&self.certificate_path).await?;
        if !pem.contains("-----BEGIN CERTIFICATE-----") || pem.contains("PRIVATE KEY") {
            return Err(PlatformError::InvalidInput(
                "Public PEM certificate required".to_string(),
            ));
        }
        let _ = cert::parse_public_certificate(&pem)?;
        Ok(pem)
    }

    fn installer_name(pem: &str) -> Result<String, PlatformError> {
        Ok(format!(
            "streamglass-ca-{}.crt",
            cert::subject_hash_old(pem)?
        ))
    }

    async fn keeping_reverses<F, Fut>(
        &self,
        adb: &str,
        id: &str,
        change: F,
        owned: &[u16],
    ) -> Result<String, PlatformError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<String, PlatformError>>,
    {
        let listing = self
            .optional(adb, &["-s", id, "reverse", "--list"], 15000)
            .await
            .unwrap_or_default();
        let before: Vec<(String, String)> = listing
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.trim().split_whitespace().collect();
                if parts.len() < 3 {
                    return None;
                }
                let from = parts[parts.len() - 2];
                let to = parts[parts.len() - 1];
                if !TCP_PORT_RE.is_match(from) || !REVERSE_TARGET_RE.is_match(to) {
                    return None;
                }
                let port: u16 = from[4..].parse().ok()?;
                if owned.contains(&port) {
                    return None;
                }
                Some((from.to_string(), to.to_string()))
            })
            .collect();

        let result = change().await?;
        self.optional(adb, &["-s", id, "wait-for-device"], 10000)
            .await;
        for (from, to) in before {
            self.optional(
                adb,
                &["-s", id, "reverse", "--no-rebind", &from, &to],
                15000,
            )
            .await;
        }
        Ok(result)
    }

    async fn installer(&self, adb: &str, id: &str) -> Result<String, PlatformError> {
        let name = Self::installer_name(&self.public_cert().await?)?;
        let target = format!("/sdcard/Download/{name}");
        let cert_str = self.certificate_path.to_string_lossy().into_owned();
        self.run(adb, &["-s", id, "push", &cert_str, &target], 15000)
            .await?;
        let file_uri = format!("file://{target}");
        self.optional(
            adb,
            &[
                "-s",
                id,
                "shell",
                "am",
                "broadcast",
                "-a",
                "android.intent.action.MEDIA_SCANNER_SCAN_FILE",
                "-d",
                &file_uri,
            ],
            15000,
        )
        .await;
        self.run(
            adb,
            &[
                "-s",
                id,
                "shell",
                "am",
                "start",
                "-a",
                "android.settings.SECURITY_SETTINGS",
            ],
            15000,
        )
        .await?;
        Ok(name)
    }

    /// Connect and configure proxy/CA/Metro for an Android device or booted iOS simulator.
    pub async fn connect(&self, req: DeviceConnectRequest) -> Result<ConnectResult, PlatformError> {
        let key = Self::key_of(req.platform, &req.id);
        self.inner.lock().inflight.insert(key.clone());
        let queue = Arc::clone(self.host.action_queue());
        let _guard = queue.lock().await;
        let res = self.connect_inner(req.clone(), None).await;
        {
            let mut guard = self.inner.lock();
            guard.inflight.remove(&key);
            guard.previous.insert(key);
        }
        res
    }

    async fn connect_inner(
        &self,
        req: DeviceConnectRequest,
        existing_inv: Option<DeviceInventory>,
    ) -> Result<ConnectResult, PlatformError> {
        Self::validate(&req)?;
        let inv = match existing_inv {
            Some(i) => i,
            None => self.inventory().await?,
        };
        let proxy_port = self.proxy_port();
        let mut connection = DeviceConnection {
            proxy: ProxyStepStatus {
                status: "running".to_string(),
                value: None,
            },
            cert: CertStepStatus {
                status: "pending".to_string(),
                mode: None,
                file: None,
                detail: None,
            },
            metro: MetroStepStatus {
                status: "off".to_string(),
                detail: None,
            },
            connected_at: (self.now_ms)(),
        };
        let key = Self::key_of(req.platform, &req.id);

        let step_result: Result<(), PlatformError> = async {
            if req.platform == DevicePlatform::IosSimulator {
                if !inv.ios_simulators.iter().any(|d| d.udid == req.id) {
                    return Err(PlatformError::InvalidInput(
                        "Select a booted simulator".to_string(),
                    ));
                }
                let owned = !self.host.mac_monitor_enabled().await?;
                self.public_cert().await?;
                self.host.ensure_proxy_listening().await?;
                let cert_str = self.certificate_path.to_string_lossy().into_owned();
                self.run(
                    "/usr/bin/xcrun",
                    &["simctl", "keychain", &req.id, "add-root-cert", &cert_str],
                    15000,
                )
                .await?;
                connection.cert = CertStepStatus {
                    status: "ok".to_string(),
                    mode: Some("simulator".to_string()),
                    file: None,
                    detail: None,
                };
                let metro = req.metro.unwrap_or(
                    inv.metro.mode == MetroMode::Always
                        || (inv.metro.mode == MetroMode::Auto && inv.metro.running),
                );
                connection.metro = if metro {
                    MetroStepStatus {
                        status: "ok".to_string(),
                        detail: Some("localhost:8081 is this Mac; nothing to change.".to_string()),
                    }
                } else {
                    MetroStepStatus {
                        status: "off".to_string(),
                        detail: None,
                    }
                };
                // Without admin rights (or when the prompt is declined) the simulator stays set
                // up with its certificate and the proxy step becomes "manual": the user sets the
                // Mac proxy in System Settings. Saving the setup stops auto-connect retrying it.
                let proxy_status = match self
                    .host
                    .perform_mac_proxy_action("mac-enable-proxy", false, false)
                    .await
                {
                    Ok(()) => "ok",
                    Err(err) if err.is_proxy_permission() => "manual",
                    Err(err) => return Err(err),
                };
                connection.proxy = ProxyStepStatus {
                    status: proxy_status.to_string(),
                    value: Some(format!("127.0.0.1:{proxy_port}")),
                };
                self.inner
                    .lock()
                    .connections
                    .insert(key.clone(), connection.clone());
                let mut state = self.host.read_state().await?;
                let prev_owned = state
                    .get(&key)
                    .and_then(|v| v.get("macOwned"))
                    .and_then(|v| v.as_bool());
                state.insert(
                    key.clone(),
                    serde_json::json!({ "macOwned": prev_owned.unwrap_or(owned) }),
                );
                self.host.save_state(state).await?;
            } else {
                let device = inv
                    .android
                    .iter()
                    .find(|d| d.serial == req.id && d.state == AdbDeviceState::Device)
                    .cloned()
                    .ok_or_else(|| {
                        PlatformError::InvalidInput(
                            "Select an authorized online Android device".to_string(),
                        )
                    })?;
                let manages_proxy =
                    device.kind == AndroidKind::Emulator && EMULATOR_SERIAL_RE.is_match(&req.id);
                if !manages_proxy && (!inv.lan.enabled || inv.lan.address.is_none()) {
                    return Err(PlatformError::InvalidInput(
                        "Enable local network access before setting up the phone’s Wi-Fi proxy"
                            .to_string(),
                    ));
                }
                let proxy_value = manages_proxy.then(|| format!("10.0.2.2:{proxy_port}"));
                let pem = self.public_cert().await?;
                self.host.ensure_proxy_listening().await?;
                let adb = self
                    .host
                    .adb_path()
                    .await
                    .ok_or_else(|| PlatformError::Command("adb unavailable".to_string()))?;

                let mut state = self.host.read_state().await?;
                let hw = self.hardware_id(&req.id);
                if let Some(existing_hw) = state
                    .get(&key)
                    .and_then(Self::parse_setup)
                    .and_then(|s| s.hardware_id)
                    && hw.as_deref() != Some(existing_hw.as_str())
                {
                    return Err(PlatformError::InvalidInput(
                        "This ADB address has saved settings for a different phone. \
                         Reconnect that phone to restore its proxy."
                            .to_string(),
                    ));
                }

                let prior_key = device
                    .saved_proxy_id
                    .as_deref()
                    .map(|id| Self::key_of(DevicePlatform::Android, id));
                let prior = prior_key
                    .as_deref()
                    .and_then(|pk| state.get(pk))
                    .or_else(|| state.get(&key));
                if !manages_proxy
                    && let Some(p) = prior
                    && Self::parse_setup(p).is_none_or(|s| s.proxy_managed)
                {
                    return Err(PlatformError::InvalidInput(
                        "Revert this phone’s saved global proxy before setting up its Wi-Fi proxy."
                            .to_string(),
                    ));
                }

                if let Some(pk) = prior_key.as_deref()
                    && pk != key
                    && let Some(mut migrated) = state.remove(pk)
                {
                    if let Some(setup_obj) =
                        migrated.get_mut("setup").and_then(|v| v.as_object_mut())
                    {
                        setup_obj.insert("reverses".to_string(), Value::Array(Vec::new()));
                    }
                    state.entry(key.clone()).or_insert(migrated);
                    self.inner.lock().connections.remove(pk);
                }

                if !state.contains_key(&key) {
                    let mut entry = Map::new();
                    if manages_proxy {
                        for name in PROXY_KEYS {
                            let val = self
                                .run(
                                    &adb,
                                    &["-s", &req.id, "shell", "settings", "get", "global", name],
                                    15000,
                                )
                                .await?;
                            entry.insert(name.to_string(), Value::String(val));
                        }
                    }
                    state.insert(key.clone(), Value::Object(entry));
                }

                let mut setup = Self::parse_setup(&state[&key]).unwrap_or(AndroidSetupRecord {
                    reverses: Vec::new(),
                    api_level: device.api_level,
                    hardware_id: None,
                    transport: None,
                    desired: None,
                    proxy_value: None,
                    proxy_managed: manages_proxy,
                    was_root: None,
                    system_ca: None,
                    connection: None,
                });
                if let Some(ref h) = hw {
                    setup.hardware_id = Some(h.clone());
                }
                setup.transport = Some(device.transport);
                setup.proxy_value = proxy_value.clone();
                setup.proxy_managed = manages_proxy;

                if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                    obj.insert("setup".to_string(), serde_json::to_value(&setup)?);
                }
                self.host.save_state(state.clone()).await?;

                if let Some(ref pv) = proxy_value {
                    self.run(
                        &adb,
                        &[
                            "-s",
                            &req.id,
                            "shell",
                            "settings",
                            "put",
                            "global",
                            "http_proxy",
                            pv,
                        ],
                        15000,
                    )
                    .await?;
                    connection.proxy = ProxyStepStatus {
                        status: "ok".to_string(),
                        value: Some(pv.clone()),
                    };
                } else {
                    connection.proxy = ProxyStepStatus {
                        status: "pending".to_string(),
                        value: None,
                    };
                }

                let mut rooted = false;
                if device.rootable && device.kind == AndroidKind::Emulator {
                    let was_root = self
                        .optional(&adb, &["-s", &req.id, "shell", "id", "-u"], 15000)
                        .await
                        .is_some_and(|s| s.trim() == "0");
                    let root_res = if was_root {
                        Ok("already root".to_string())
                    } else {
                        self.keeping_reverses(
                            &adb,
                            &req.id,
                            || async { self.run(&adb, &["-s", &req.id, "root"], 15000).await },
                            &[],
                        )
                        .await
                    };
                    if let Ok(result) = root_res {
                        rooted = !UNROOTABLE_MSG_RE.is_match(&result);
                    }
                    if rooted {
                        self.run(&adb, &["-s", &req.id, "wait-for-device"], 10000)
                            .await?;
                        if setup.was_root.is_none() {
                            setup.was_root = Some(was_root);
                            if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                                obj.insert("setup".to_string(), serde_json::to_value(&setup)?);
                            }
                            self.host.save_state(state.clone()).await?;
                        }
                    }
                }

                if rooted {
                    let api_level = device.api_level.ok_or_else(|| {
                        PlatformError::InvalidInput(
                            "Cannot determine Android API level for system CA installation"
                                .to_string(),
                        )
                    })?;
                    let hash = cert::subject_hash_old(&pem)?;
                    let boot_id = self
                        .optional(
                            &adb,
                            &[
                                "-s",
                                &req.id,
                                "shell",
                                "cat",
                                "/proc/sys/kernel/random/boot_id",
                            ],
                            15000,
                        )
                        .await
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    setup.system_ca = Some(SystemCaRecord {
                        hash: hash.clone(),
                        api_level,
                        boot_id,
                    });
                    if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                        obj.insert("setup".to_string(), serde_json::to_value(&setup)?);
                    }
                    self.host.save_state(state.clone()).await?;

                    let cert_str = self.certificate_path.to_string_lossy().into_owned();
                    let remote_cert = format!("/data/local/tmp/streamglass-{hash}.0");
                    self.run(
                        &adb,
                        &["-s", &req.id, "push", &cert_str, &remote_cert],
                        15000,
                    )
                    .await?;
                    let script = system_ca_script(&hash, api_level, SystemCaAction::Install)?;
                    let quoted_script = runner::shell_quote(&script);
                    self.run(
                        &adb,
                        &["-s", &req.id, "shell", "sh", "-c", &quoted_script],
                        15000,
                    )
                    .await?;
                    connection.cert = CertStepStatus {
                        status: "ok".to_string(),
                        mode: Some("system".to_string()),
                        file: None,
                        detail: Some(
                            "System CA installed until reboot (re-applied automatically). Apps \
                             using Android’s trust store accept it after they restart; browsers \
                             with their own root store, such as recent Chrome, may still reject \
                             it."
                            .to_string(),
                        ),
                    };
                } else {
                    let file = self.installer(&adb, &req.id).await?;
                    connection.cert = CertStepStatus {
                        status: "pending".to_string(),
                        mode: Some("user".to_string()),
                        file: Some(file),
                        detail: None,
                    };
                }

                let metro = req.metro.unwrap_or(
                    inv.metro.mode == MetroMode::Always
                        || (inv.metro.mode == MetroMode::Auto && inv.metro.running),
                );
                let ports: Vec<u16> = if metro && device.transport != AndroidTransport::Wifi {
                    vec![8081]
                } else {
                    Vec::new()
                };
                for port in ports {
                    let listing = self
                        .run(&adb, &["-s", &req.id, "reverse", "--list"], 15000)
                        .await?;
                    let port_str = format!("tcp:{port}");
                    let existing_target = listing.lines().find_map(|line| {
                        let parts: Vec<&str> = line.trim().split_whitespace().collect();
                        if parts.len() >= 2 && parts[parts.len() - 2] == port_str {
                            Some(parts[parts.len() - 1].to_string())
                        } else {
                            None
                        }
                    });
                    if let Some(ref target_port) = existing_target {
                        if target_port != &port_str {
                            return Err(PlatformError::Command(format!(
                                "Port {port} is already reversed by another tool"
                            )));
                        }
                    } else {
                        if !setup.reverses.contains(&port) {
                            setup.reverses.push(port);
                        }
                        if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                            obj.insert("setup".to_string(), serde_json::to_value(&setup)?);
                        }
                        self.host.save_state(state.clone()).await?;
                        self.run(
                            &adb,
                            &[
                                "-s",
                                &req.id,
                                "reverse",
                                "--no-rebind",
                                &port_str,
                                &port_str,
                            ],
                            15000,
                        )
                        .await?;
                    }
                }

                connection.metro = if !metro {
                    MetroStepStatus {
                        status: "off".to_string(),
                        detail: None,
                    }
                } else if device.transport == AndroidTransport::Wifi {
                    MetroStepStatus {
                        status: "skipped".to_string(),
                        detail: Some("Use the Mac LAN address for Metro on Wi-Fi".to_string()),
                    }
                } else {
                    MetroStepStatus {
                        status: "ok".to_string(),
                        detail: None,
                    }
                };
                setup.desired = Some(req.clone());
                setup.connection = Some(connection.clone());
                self.inner
                    .lock()
                    .connections
                    .insert(key.clone(), connection.clone());
                if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                    obj.insert("setup".to_string(), serde_json::to_value(&setup)?);
                }
                self.host.save_state(state).await?;
            }
            Ok(())
        }
        .await;

        match step_result {
            Ok(()) => {
                {
                    let mut guard = self.inner.lock();
                    guard.previous.insert(key);
                    guard.has_desired = true;
                }
                self.schedule();
                let message = if connection.proxy.status == "manual" {
                    format!(
                        "Simulator certificate installed. Set the Mac proxy to {} manually: \
                         System Settings › Wi-Fi › Details › Proxies, then turn on Web proxy \
                         (HTTP) and Secure web proxy (HTTPS).",
                        connection.proxy.value.as_deref().unwrap_or("127.0.0.1")
                    )
                } else if connection.proxy.status == "pending" {
                    "Set the proxy for the current Wi-Fi network on the phone. \
                     The CA certificate is ready in Downloads."
                        .to_string()
                } else if connection.cert.status == "pending" {
                    "Proxy connected. Install the CA certificate from Downloads, then confirm."
                        .to_string()
                } else {
                    "Device connected".to_string()
                };
                Ok(ConnectResult {
                    ok: true,
                    connection,
                    message,
                    inventory: self.publish().await?,
                })
            }
            Err(error) => {
                if connection.proxy.status == "running" {
                    connection.proxy.status = "error".to_string();
                } else {
                    connection.cert.status = "error".to_string();
                    connection.cert.detail = Some(error.to_string());
                }
                if self.inner.lock().has_desired {
                    self.schedule();
                }
                Ok(ConnectResult {
                    ok: false,
                    connection,
                    message: error.to_string(),
                    inventory: self.publish().await?,
                })
            }
        }
    }

    /// Disconnect a device and restore its previously saved proxy, reverse, and CA settings.
    pub async fn disconnect(
        &self,
        req: DeviceConnectRequest,
    ) -> Result<DisconnectResult, PlatformError> {
        let key = Self::key_of(req.platform, &req.id);
        self.inner.lock().inflight.insert(key.clone());
        let queue = Arc::clone(self.host.action_queue());
        let _guard = queue.lock().await;
        let res = self.disconnect_inner(req, false, None).await;
        {
            let mut guard = self.inner.lock();
            guard.inflight.remove(&key);
            guard.previous.insert(key);
        }
        res
    }

    /// Reboot a prepared iOS simulator so newly installed CA trust takes effect.
    pub async fn reboot_simulator(
        &self,
        req: DeviceConnectRequest,
    ) -> Result<RebootSimulatorResult, PlatformError> {
        let queue = Arc::clone(self.host.action_queue());
        let _guard = queue.lock().await;
        Self::validate(&req)?;
        if req.platform != DevicePlatform::IosSimulator {
            return Err(PlatformError::InvalidInput(
                "Select a booted iOS simulator".to_string(),
            ));
        }
        let inv = self.inventory().await?;
        let Some(simulator) = inv.ios_simulators.into_iter().find(|d| d.udid == req.id) else {
            return Err(PlatformError::InvalidInput(
                "Select a booted iOS simulator".to_string(),
            ));
        };
        if simulator
            .connection
            .as_ref()
            .is_none_or(|c| c.cert.status != "ok")
        {
            return Err(PlatformError::InvalidInput(
                "Connect the simulator to install the certificate first".to_string(),
            ));
        }
        self.run(
            "/usr/bin/xcrun",
            &["simctl", "reboot", &simulator.udid],
            60_000,
        )
        .await?;
        self.run(
            "/usr/bin/xcrun",
            &["simctl", "bootstatus", &simulator.udid],
            120_000,
        )
        .await?;
        let inventory = self.publish().await?;
        Ok(RebootSimulatorResult {
            message: format!(
                "{} rebooted. Reopen your app and make an HTTPS request to verify capture.",
                simulator.name
            ),
            inventory,
        })
    }

    async fn disconnect_inner(
        &self,
        req: DeviceConnectRequest,
        quiet: bool,
        existing_inv: Option<DeviceInventory>,
    ) -> Result<DisconnectResult, PlatformError> {
        Self::validate(&req)?;
        let requested_key = Self::key_of(req.platform, &req.id);
        let mut state = self.host.read_state().await?;
        let mut key = requested_key.clone();
        let mut target = req.id.clone();

        if req.platform == DevicePlatform::Android {
            let inv = match existing_inv {
                Some(i) => i,
                None => self.inventory().await?,
            };
            if let Some(device) = inv.android.iter().find(|row| {
                row.state == AdbDeviceState::Device
                    && row.saved_proxy_id.is_some()
                    && (row.serial == req.id
                        || row.saved_proxy_id.as_deref() == Some(req.id.as_str()))
            }) {
                let saved_id = device.saved_proxy_id.as_deref().unwrap_or("");
                key = Self::key_of(DevicePlatform::Android, saved_id);
                target = device.serial.clone();
            } else if state.contains_key(&requested_key) {
                return Err(PlatformError::InvalidInput(
                    "Reconnect the Android device over USB or wireless ADB, then retry Revert. \
                     Its saved proxy settings were kept."
                        .to_string(),
                ));
            }
        }

        let saved_val = state.get(&key).cloned();
        if req.platform == DevicePlatform::Android && saved_val.is_none() {
            return Err(PlatformError::InvalidInput(
                "No saved Streamglass settings for this Android device.".to_string(),
            ));
        }

        if let Some(saved_val) = saved_val {
            if req.platform == DevicePlatform::Android {
                let saved_obj = saved_val.as_object().cloned().unwrap_or_default();
                let mut setup = Self::parse_setup(&saved_val);
                let adb = self.host.adb_path().await.ok_or_else(|| {
                    PlatformError::Command(
                        "adb unavailable; saved configuration retained".to_string(),
                    )
                })?;

                let proxy_managed = setup.as_ref().is_none_or(|s| s.proxy_managed);
                let current = if !proxy_managed {
                    None
                } else {
                    Some(
                        self.run(
                            &adb,
                            &[
                                "-s",
                                &target,
                                "shell",
                                "settings",
                                "get",
                                "global",
                                "http_proxy",
                            ],
                            15000,
                        )
                        .await?,
                    )
                };
                let clears_proxy = proxy_managed && has_no_proxy(&saved_obj);

                let should_restore_proxy = setup.is_none()
                    || (proxy_managed
                        && current.as_deref()
                            == setup.as_ref().and_then(|s| s.proxy_value.as_deref()));

                if should_restore_proxy {
                    if let Some(ref mut s) = setup
                        && let Some(identity) = self.hardware_id(&target)
                        && s.hardware_id.is_none()
                    {
                        s.hardware_id = Some(identity);
                        if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                            obj.insert("setup".to_string(), serde_json::to_value(&*s)?);
                        }
                        self.host.save_state(state.clone()).await?;
                    }

                    if clears_proxy {
                        for name in [PROXY_KEYS[1], PROXY_KEYS[2], PROXY_KEYS[3], PROXY_KEYS[0]] {
                            self.run(
                                &adb,
                                &["-s", &target, "shell", "settings", "delete", "global", name],
                                15000,
                            )
                            .await?;
                        }
                    } else {
                        for name in PROXY_KEYS {
                            let Some(val) = saved_obj.get(name).and_then(|v| v.as_str()) else {
                                continue;
                            };
                            if val == "null" {
                                self.run(
                                    &adb,
                                    &["-s", &target, "shell", "settings", "delete", "global", name],
                                    15000,
                                )
                                .await?;
                            } else {
                                let quoted = runner::shell_quote(val);
                                self.run(
                                    &adb,
                                    &[
                                        "-s", &target, "shell", "settings", "put", "global", name,
                                        &quoted,
                                    ],
                                    15000,
                                )
                                .await?;
                            }
                        }
                    }

                    let mut restored = Map::new();
                    for name in PROXY_KEYS {
                        let v = self
                            .run(
                                &adb,
                                &["-s", &target, "shell", "settings", "get", "global", name],
                                15000,
                            )
                            .await?;
                        restored.insert(name.to_string(), Value::String(v));
                    }
                    let mismatch = if clears_proxy {
                        !has_no_proxy(&restored)
                    } else {
                        PROXY_KEYS.iter().any(|name| {
                            saved_obj
                                .get(*name)
                                .and_then(|v| v.as_str())
                                .is_some_and(|expected| {
                                    restored.get(*name).and_then(|v| v.as_str()) != Some(expected)
                                })
                        })
                    };
                    if mismatch {
                        return Err(PlatformError::Command(
                            "Android did not restore the saved proxy settings. \
                             Reconnect the device and retry Revert."
                                .to_string(),
                        ));
                    }
                }

                if clears_proxy
                    && !target.starts_with("emulator-")
                    && let Some(ref pv) = setup.as_ref().and_then(|s| s.proxy_value.clone())
                    && matches!(
                        current.as_deref(),
                        Some(c) if c == pv.as_str() || matches!(c, "" | ":0" | "null")
                    )
                {
                    let connectivity = self
                        .optional(
                            &adb,
                            &["-s", &target, "shell", "dumpsys", "connectivity"],
                            15000,
                        )
                        .await
                        .unwrap_or_default();
                    if let Some(caps) = GLOBAL_PROXY_DUMPSYS_RE.captures(&connectivity)
                        && format!("{}:{}", &caps[1], &caps[2]) == *pv
                    {
                        return Err(PlatformError::Command(
                            "The saved global proxy is off. Android is still using a cached \
                             proxy. Restart the phone, then retry Revert."
                                .to_string(),
                        ));
                    }
                }

                if key == Self::key_of(DevicePlatform::Android, &target)
                    && let Some(ref s) = setup
                {
                    for port in &s.reverses {
                        let listing = self
                            .run(&adb, &["-s", &target, "reverse", "--list"], 15000)
                            .await?;
                        let port_str = format!("tcp:{port}");
                        let has_exact = listing.lines().any(|line| {
                            let p: Vec<&str> = line.trim().split_whitespace().collect();
                            p.len() >= 2 && p[p.len() - 2] == port_str && p[p.len() - 1] == port_str
                        });
                        if has_exact {
                            self.run(
                                &adb,
                                &["-s", &target, "reverse", "--remove", &port_str],
                                15000,
                            )
                            .await?;
                        }
                    }
                }

                if let Some(file) = setup
                    .as_ref()
                    .and_then(|s| s.connection.as_ref())
                    .and_then(|c| c.cert.file.as_deref())
                    && CERT_FILE_RE.is_match(file)
                {
                    let remote = format!("/sdcard/Download/{file}");
                    self.optional(&adb, &["-s", &target, "shell", "rm", "-f", &remote], 15000)
                        .await;
                }

                if let Some(sys_ca) = setup.as_ref().and_then(|s| s.system_ca.as_ref()) {
                    let now_boot = self
                        .optional(
                            &adb,
                            &[
                                "-s",
                                &target,
                                "shell",
                                "cat",
                                "/proc/sys/kernel/random/boot_id",
                            ],
                            15000,
                        )
                        .await
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let rebooted = sys_ca
                        .boot_id
                        .as_deref()
                        .zip(now_boot.as_deref())
                        .is_some_and(|(old, new)| old != new);

                    if self
                        .optional(&adb, &["-s", &target, "shell", "id", "-u"], 15000)
                        .await
                        .is_none_or(|u| u.trim() != "0")
                    {
                        let _ = self
                            .keeping_reverses(
                                &adb,
                                &target,
                                || async {
                                    Ok(self
                                        .optional(&adb, &["-s", &target, "root"], 15000)
                                        .await
                                        .unwrap_or_default())
                                },
                                &[],
                            )
                            .await;
                    }

                    if !rebooted {
                        let script = system_ca_script(
                            &sys_ca.hash,
                            sys_ca.api_level,
                            SystemCaAction::Revert,
                        )?;
                        let quoted = runner::shell_quote(&script);
                        if self
                            .run(&adb, &["-s", &target, "shell", "sh", "-c", &quoted], 15000)
                            .await
                            .is_err()
                        {
                            return Err(PlatformError::Command(
                                "Proxy restored. System CA mounts could not be removed; reboot the \
                                 emulator to clear temporary trust, then retry Revert."
                                    .to_string(),
                            ));
                        }
                    }

                    let tmp_cert = format!("/data/local/tmp/streamglass-{}.0", sys_ca.hash);
                    let tmp_dir = format!("/data/local/tmp/streamglass-ca-{}", sys_ca.hash);
                    self.optional(
                        &adb,
                        &["-s", &target, "shell", "rm", "-rf", &tmp_cert, &tmp_dir],
                        15000,
                    )
                    .await;

                    if setup.as_ref().and_then(|s| s.was_root) == Some(false) {
                        let owned = setup.as_ref().map(|s| s.reverses.as_slice()).unwrap_or(&[]);
                        let _ = self
                            .keeping_reverses(
                                &adb,
                                &target,
                                || async {
                                    Ok(self
                                        .optional(&adb, &["-s", &target, "unroot"], 15000)
                                        .await
                                        .unwrap_or_default())
                                },
                                owned,
                            )
                            .await;
                    }
                }
            } else if saved_val
                .get("macOwned")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                let other = state
                    .keys()
                    .find(|k| k.starts_with("ios-simulator:") && *k != &key)
                    .cloned();
                if let Some(next_key) = other {
                    if let Some(obj) = state.get_mut(&next_key).and_then(|v| v.as_object_mut()) {
                        obj.insert("macOwned".to_string(), Value::Bool(true));
                    }
                    self.host.save_state(state).await?;
                } else {
                    self.host
                        .perform_mac_proxy_action("mac-restore-proxy", true, true)
                        .await?;
                }
            }
        }

        let mut latest = self.host.read_state().await?;
        latest.remove(&key);
        self.host.save_state(latest.clone()).await?;
        {
            let mut guard = self.inner.lock();
            guard.connections.remove(&key);
            guard.previous.insert(Self::key_of(req.platform, &target));
            guard.has_desired = latest
                .values()
                .any(|v| Self::parse_setup(v).and_then(|s| s.desired).is_some());
        }
        self.schedule();

        Ok(DisconnectResult {
            ok: true,
            message: if req.platform == DevicePlatform::IosSimulator {
                "Proxy restored. Simulator CA trust remains installed.".to_string()
            } else {
                "Saved configuration restored".to_string()
            },
            inventory: if quiet {
                None
            } else {
                Some(self.publish().await?)
            },
        })
    }

    /// Revert all Streamglass-owned device and Mac proxy settings.
    pub async fn revert_all(&self) -> Result<RevertAllResult, PlatformError> {
        self.revert_generation.fetch_add(1, Ordering::SeqCst);
        let queue = Arc::clone(self.host.action_queue());
        let _guard = queue.lock().await;
        self.revert_all_inner(false).await
    }

    pub(crate) async fn revert_all_inner(
        &self,
        quit: bool,
    ) -> Result<RevertAllResult, PlatformError> {
        let state = self.host.read_state().await?;
        let mut errors: Vec<String> = Vec::new();
        let needs_inv = state
            .iter()
            .any(|(key, val)| key.starts_with("android:") && (!quit || val.get("setup").is_some()));
        let inv = if needs_inv {
            Some(self.inventory().await?)
        } else {
            None
        };

        let mut has_unmatched_android = false;
        let mut deferred_targets = Vec::new();
        let keys: Vec<String> = state.keys().cloned().collect();

        for key in keys {
            let android = key.starts_with("android:");
            if !android && !key.starts_with("ios-simulator:") {
                continue;
            }
            if quit && !android {
                continue;
            }
            if quit && state[&key].get("setup").is_none() {
                deferred_targets.push(key);
                continue;
            }
            let id = key
                .split_once(':')
                .map(|(_, rest)| rest.to_string())
                .unwrap_or_default();
            if android
                && !inv.as_ref().is_some_and(|i| {
                    i.android.iter().any(|d| {
                        d.state == AdbDeviceState::Device
                            && d.saved_proxy_id.as_deref() == Some(id.as_str())
                    })
                })
            {
                if quit {
                    deferred_targets.push(key);
                } else {
                    has_unmatched_android = true;
                }
                continue;
            }
            let platform = if android {
                DevicePlatform::Android
            } else {
                DevicePlatform::IosSimulator
            };
            if let Err(err) = self
                .disconnect_inner(
                    DeviceConnectRequest {
                        platform,
                        id,
                        metro: None,
                    },
                    true,
                    inv.clone(),
                )
                .await
            {
                let msg = err.to_string();
                if !errors.contains(&msg) {
                    errors.push(msg);
                }
            }
        }

        if !quit {
            let latest = self.host.read_state().await?;
            if self.host.mac_monitor_enabled().await?
                || latest.keys().any(|k| k.starts_with("mac:"))
            {
                if let Err(err) = self
                    .host
                    .perform_mac_proxy_action("mac-restore-proxy", true, true)
                    .await
                {
                    errors.push(err.to_string());
                }
            }
        }

        if has_unmatched_android {
            errors.push(
                "Unmatched Android restore records were kept. If a phone still uses a Streamglass \
                 proxy, connect it by USB and retry."
                    .to_string(),
            );
        }

        Ok(RevertAllResult {
            ok: errors.is_empty(),
            message: if errors.is_empty() {
                "Saved device settings restored".to_string()
            } else {
                errors.join("\n")
            },
            deferred_targets: quit.then_some(deferred_targets),
            inventory: if quit {
                None
            } else {
                Some(self.publish().await?)
            },
        })
    }

    /// Reconcile newly attached or rebooted devices against persisted `reapply` / `autoConnect`
    /// options.
    pub async fn reconcile(&self) -> Result<(), PlatformError> {
        if self.stopped.load(Ordering::SeqCst)
            || self
                .ticking
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(());
        }
        struct ResetTick(Arc<AtomicBool>);
        impl Drop for ResetTick {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _reset = ResetTick(Arc::clone(&self.ticking));

        let generation = self.revert_generation.load(Ordering::SeqCst);
        let inv = self.inventory().await?;
        let opts = self.load_options().await?;
        let state = self.host.read_state().await?;

        let mut current: HashSet<String> = inv
            .android
            .iter()
            .filter(|d| d.state == AdbDeviceState::Device)
            .map(|d| format!("android:{}", d.serial))
            .collect();
        for sim in &inv.ios_simulators {
            current.insert(format!("ios-simulator:{}", sim.udid));
        }

        let keys_snapshot: Vec<String> = current.iter().cloned().collect();
        for key in keys_snapshot {
            if self.stopped.load(Ordering::SeqCst)
                || generation != self.revert_generation.load(Ordering::SeqCst)
            {
                return Ok(());
            }
            {
                let guard = self.inner.lock();
                if guard.previous.contains(&key) || guard.inflight.contains(&key) {
                    continue;
                }
            }

            let saved = state.get(&key);
            let (platform, id) = if let Some(rest) = key.strip_prefix("android:") {
                (DevicePlatform::Android, rest.to_string())
            } else if let Some(rest) = key.strip_prefix("ios-simulator:") {
                (DevicePlatform::IosSimulator, rest.to_string())
            } else {
                continue;
            };
            let device = inv.android.iter().find(|d| d.serial == id);

            if let Some(saved_val) = saved
                && Self::parse_setup(saved_val).is_some()
                && opts.reapply
                && device.is_some_and(|d| {
                    matches!(
                        d.transport,
                        AndroidTransport::Emulator | AndroidTransport::Usb
                    )
                })
            {
                let boot_ok = match self.host.adb_path().await {
                    Some(bin) => self
                        .optional(
                            &bin,
                            &["-s", &id, "shell", "getprop", "sys.boot_completed"],
                            15000,
                        )
                        .await
                        .is_some_and(|s| s.trim() == "1"),
                    None => false,
                };
                if !boot_ok {
                    current.remove(&key);
                    continue;
                }
                self.inner.lock().inflight.insert(key.clone());
                let res_ok = {
                    let queue = Arc::clone(self.host.action_queue());
                    let _guard = queue.lock().await;
                    let latest = self.host.read_state().await?;
                    let outcome = if let Some(desired) = latest
                        .get(&key)
                        .and_then(Self::parse_setup)
                        .and_then(|s| s.desired)
                    {
                        self.connect_inner(desired, None)
                            .await
                            .map(|r| r.ok)
                            .unwrap_or(false)
                    } else {
                        true
                    };
                    self.inner.lock().inflight.remove(&key);
                    outcome
                };

                let mut guard = self.inner.lock();
                let tries = guard.retries.get(&key).copied().unwrap_or(0) + 1;
                if res_ok || tries >= 5 {
                    guard.retries.remove(&key);
                } else {
                    guard.retries.insert(key.clone(), tries);
                    current.remove(&key);
                }
            } else if saved.is_none()
                && opts.auto_connect
                && (platform == DevicePlatform::IosSimulator
                    || device.is_some_and(|d| d.kind == AndroidKind::Emulator))
            {
                let queue = Arc::clone(self.host.action_queue());
                let _guard = queue.lock().await;
                if generation == self.revert_generation.load(Ordering::SeqCst)
                    && !self.host.read_state().await?.contains_key(&key)
                {
                    let _ = self
                        .connect_inner(
                            DeviceConnectRequest {
                                platform,
                                id,
                                metro: None,
                            },
                            None,
                        )
                        .await?;
                }
            }
        }

        let should_emit = {
            let mut guard = self.inner.lock();
            guard.previous = current;
            guard.watching || guard.pairing_state.is_some()
        };
        if should_emit {
            let _ = self.publish().await?;
        }
        Ok(())
    }

    fn schedule(&self) {
        let mut guard = self.inner.lock();
        if let Some(handle) = guard.timer.take() {
            handle.abort();
        }
        let Some(ref opts) = guard.options else {
            return;
        };
        if self.stopped.load(Ordering::SeqCst)
            || !(guard.watching || (opts.reapply && guard.has_desired) || opts.auto_connect)
        {
            return;
        }
        let period = Duration::from_millis(if guard.watching { 2000 } else { 10000 });
        let me = self.clone();
        guard.timer = Some(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let _ = me.reconcile().await;
            }
        }));
    }

    /// Enable or disable fast foreground device polling (`on = true` polls every 2s).
    pub async fn watch(&self, on: bool) -> Result<(), PlatformError> {
        self.inner.lock().watching = on;
        self.load_options().await?;
        self.schedule();
        if on {
            self.publish().await?;
        }
        Ok(())
    }

    /// Update and persist [`DeviceSetupOptions`] from `patch` and return refreshed inventory.
    pub async fn set_options(
        &self,
        patch: DeviceSetupOptionsPatch,
    ) -> Result<DeviceInventory, PlatformError> {
        let queue = Arc::clone(self.host.action_queue());
        let _guard = queue.lock().await;
        let mut next = self.load_options().await?;
        if let Some(v) = patch.reapply {
            next.reapply = v;
        }
        if let Some(v) = patch.revert_on_quit {
            next.revert_on_quit = v;
        }
        if let Some(v) = patch.auto_connect {
            next.auto_connect = v;
        }
        if let Some(v) = patch.metro_mode {
            next.metro_mode = v;
        }
        let encoded = serde_json::to_vec(&next)?;
        cert::write_private_atomic(&self.options_path, &encoded).await?;
        self.inner.lock().options = Some(next);
        self.schedule();
        self.publish().await
    }

    /// Mark an Android user CA installation as confirmed by the user.
    pub async fn confirm(
        &self,
        req: DeviceConnectRequest,
    ) -> Result<DeviceInventory, PlatformError> {
        Self::validate(&req)?;
        if req.platform != DevicePlatform::Android {
            return Err(PlatformError::InvalidInput("Android required".to_string()));
        }
        let queue = Arc::clone(self.host.action_queue());
        let _guard = queue.lock().await;
        let key = Self::key_of(req.platform, &req.id);
        let mut state = self.host.read_state().await?;
        let conn = {
            let guard = self.inner.lock();
            guard.connections.get(&key).cloned().or_else(|| {
                state
                    .get(&key)
                    .and_then(Self::parse_setup)
                    .and_then(|s| s.connection)
            })
        };
        if let Some(mut connection) = conn {
            if connection.cert.mode.as_deref() == Some("user") {
                connection.cert = CertStepStatus {
                    status: "ok".to_string(),
                    mode: Some("user".to_string()),
                    file: None,
                    detail: Some(
                        "Installation confirmed by user; HTTPS trust has not been probed"
                            .to_string(),
                    ),
                };
            }
            self.inner
                .lock()
                .connections
                .insert(key.clone(), connection.clone());
            if let Some(mut setup) = state.get(&key).and_then(Self::parse_setup) {
                setup.connection = Some(connection);
                if let Some(obj) = state.get_mut(&key).and_then(|v| v.as_object_mut()) {
                    obj.insert("setup".to_string(), serde_json::to_value(&setup)?);
                }
                self.host.save_state(state).await?;
            }
        }
        self.publish().await
    }

    /// Re-push the CA certificate to Downloads and reopen Android security settings.
    pub async fn reopen(&self, req: DeviceConnectRequest) -> Result<(), PlatformError> {
        Self::validate(&req)?;
        let queue = Arc::clone(self.host.action_queue());
        let _guard = queue.lock().await;
        if req.platform != DevicePlatform::Android
            || !self
                .inventory()
                .await?
                .android
                .iter()
                .any(|d| d.serial == req.id && d.state == AdbDeviceState::Device)
        {
            return Err(PlatformError::InvalidInput(
                "Select an online Android device".to_string(),
            ));
        }
        let adb = self
            .host
            .adb_path()
            .await
            .ok_or_else(|| PlatformError::Command("adb unavailable".to_string()))?;
        self.installer(&adb, &req.id).await?;
        Ok(())
    }

    /// Start a wireless ADB QR pairing session.
    pub async fn start_pairing(&self) -> Result<PairingStartResult, PlatformError> {
        self.pairing.start().await
    }

    /// Cancel any active wireless ADB QR pairing session.
    pub fn cancel_pairing(&self) {
        self.pairing.cancel();
        self.inner.lock().pairing_state = Some(PairingState::Cancelled);
    }

    /// Start background device reconciliation using persisted options and desired connections.
    pub async fn start(&self) -> Result<(), PlatformError> {
        self.stopped.store(false, Ordering::SeqCst);
        self.inner.lock().deadline_ms = None;
        self.load_options().await?;
        let state = self.host.read_state().await?;
        let has_desired = state
            .values()
            .any(|v| Self::parse_setup(v).and_then(|s| s.desired).is_some());
        self.inner.lock().has_desired = has_desired;
        self.schedule();
        Ok(())
    }

    /// Run inside the parent's `prepare_quit` queue lock.
    pub(crate) async fn prepare_quit_locked(&self) -> Result<RevertAllResult, PlatformError> {
        self.stopped.store(true, Ordering::SeqCst);
        {
            let mut guard = self.inner.lock();
            if let Some(handle) = guard.timer.take() {
                handle.abort();
            }
            guard.deadline_ms = Some((self.now_ms)() + 6000);
        }
        self.pairing.cancel();
        if self.load_options().await?.revert_on_quit {
            return self.revert_all_inner(true).await;
        }
        let state = self.host.read_state().await?;
        let deferred_targets: Vec<String> = state
            .keys()
            .filter(|k| k.starts_with("android:"))
            .cloned()
            .collect();
        Ok(RevertAllResult {
            ok: true,
            message: String::new(),
            deferred_targets: Some(deferred_targets),
            inventory: None,
        })
    }

    /// Stop all background timers and cancel any active pairing session.
    pub fn dispose(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(handle) = self.inner.lock().timer.take() {
            handle.abort();
        }
        self.pairing.cancel();
    }
}
