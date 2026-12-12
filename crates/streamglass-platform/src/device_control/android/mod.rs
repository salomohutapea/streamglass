//! Android emulators and USB or Wi-Fi devices through `adb`. Logs, storage and view
//! inspection live in submodules, each implementing one feature trait.

mod input;
mod inspect;
mod logs;
mod profile;
mod storage;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use regex::Regex;
use serde_json::Value;

use super::actions::validate_push_payload;
use super::{
    ActionOutcome, Capability, DeviceAction, DeviceApp, DeviceDriver, DeviceKind, DeviceState,
    DeviceSummary, MediaKind, MediaStore, PermissionChange, ProcessSpawner, RunningProcess,
};
use crate::applications::parse_adb_devices;
use crate::runner::{self, BoxFuture, CommandRunner, PlatformError, shell_quote};

const QUICK: Duration = Duration::from_secs(20);
const SLOW: Duration = Duration::from_secs(60);
const RECORDING_STOP: Duration = Duration::from_secs(15);
const SERIAL_CACHE: Duration = Duration::from_secs(5);
const SIZE_CACHE: Duration = Duration::from_secs(30);
const INFO_CACHE: Duration = Duration::from_secs(60);
const ADB_CACHE: Duration = Duration::from_secs(30);
const MAX_SCREENSHOT_BYTES: usize = 32 * 1024 * 1024;
const REMOTE_RECORDING_DIR: &str = "/data/local/tmp";
const NOTIFICATION_TEXT_CHARS: usize = 500;

static AVD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,128}$").expect("valid avd regex"));
static SERIAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._:@-]{1,128}$").expect("valid serial regex"));

const DEVICE_CAPABILITIES: [Capability; 12] = [
    Capability::Screenshot,
    Capability::Recording,
    Capability::OpenUrl,
    Capability::Push,
    Capability::Appearance,
    Capability::Permissions,
    Capability::ClearData,
    Capability::AppLifecycle,
    Capability::ListApps,
    Capability::Accessibility,
    Capability::AirplaneMode,
    Capability::Power,
];

const EMULATOR_ONLY: [Capability; 2] = [Capability::Location, Capability::EmulatorNetwork];

/// Where the SDK tools are; looked up on first use unless given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AndroidTools {
    pub adb: String,
    pub emulator: Option<String>,
}

impl AndroidTools {
    /// `emulator` sits next to `platform-tools` in the SDK.
    #[must_use]
    pub fn from_adb(adb: String) -> Self {
        let emulator = Path::new(&adb)
            .parent()
            .and_then(Path::parent)
            .map(|sdk| {
                sdk.join("emulator").join(if cfg!(windows) {
                    "emulator.exe"
                } else {
                    "emulator"
                })
            })
            .filter(|p| p.is_file())
            .and_then(|p| p.to_str().map(str::to_string));
        Self { adb, emulator }
    }
}

struct Recording {
    process: Box<dyn RunningProcess>,
    local: PathBuf,
    remote: String,
}

/// A device as adb sees it, with its serial when it is running.
#[derive(Debug, Clone)]
struct Resolved {
    summary: DeviceSummary,
    serial: Option<String>,
    avd: Option<String>,
}

pub struct AndroidDriver {
    runner: Arc<dyn CommandRunner>,
    spawner: Arc<dyn ProcessSpawner>,
    fixed_tools: Option<AndroidTools>,
    tools: Mutex<Option<(Instant, Option<AndroidTools>)>>,
    avds: Mutex<HashMap<String, String>>,
    info: Mutex<HashMap<String, (Instant, Option<String>, Option<String>)>>,
    recordings: Mutex<HashMap<String, Recording>>,
    serials: Mutex<HashMap<String, (Instant, String)>>,
    sizes: Mutex<HashMap<String, (Instant, (u32, u32))>>,
}

impl std::fmt::Debug for AndroidDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AndroidDriver")
            .field("recordings", &self.recordings.lock().len())
            .finish_non_exhaustive()
    }
}

impl AndroidDriver {
    #[must_use]
    pub fn new(runner: Arc<dyn CommandRunner>, spawner: Arc<dyn ProcessSpawner>) -> Self {
        Self {
            runner,
            spawner,
            fixed_tools: None,
            tools: Mutex::new(None),
            avds: Mutex::new(HashMap::new()),
            info: Mutex::new(HashMap::new()),
            recordings: Mutex::new(HashMap::new()),
            serials: Mutex::new(HashMap::new()),
            sizes: Mutex::new(HashMap::new()),
        }
    }

    /// Driver that uses the given tools instead of searching for them.
    #[must_use]
    pub fn with_tools(
        runner: Arc<dyn CommandRunner>,
        spawner: Arc<dyn ProcessSpawner>,
        tools: AndroidTools,
    ) -> Self {
        Self {
            fixed_tools: Some(tools),
            ..Self::new(runner, spawner)
        }
    }

    async fn tools(&self) -> Result<AndroidTools, PlatformError> {
        if let Some(tools) = &self.fixed_tools {
            return Ok(tools.clone());
        }
        if let Some((at, cached)) = self.tools.lock().clone()
            && at.elapsed() < ADB_CACHE
        {
            return cached.ok_or_else(no_adb);
        }
        let found = crate::devices::find_adb(self.runner.as_ref())
            .await
            .map(AndroidTools::from_adb);
        *self.tools.lock() = Some((Instant::now(), found.clone()));
        found.ok_or_else(no_adb)
    }

    async fn adb(
        &self,
        serial: &str,
        args: &[&str],
        timeout: Duration,
    ) -> Result<String, PlatformError> {
        let tools = self.tools().await?;
        let mut argv = vec!["-s", serial];
        argv.extend_from_slice(args);
        runner::run_trimmed(self.runner.as_ref(), &tools.adb, &argv, timeout).await
    }

    /// Runs one shell command line on the device; every caller quotes its own values.
    async fn shell(
        &self,
        serial: &str,
        line: &str,
        timeout: Duration,
    ) -> Result<String, PlatformError> {
        self.adb(serial, &["shell", line], timeout).await
    }

    async fn bytes(
        &self,
        serial: &str,
        args: &[&str],
        max: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>, PlatformError> {
        let tools = self.tools().await?;
        let mut argv = vec!["-s", serial];
        argv.extend_from_slice(args);
        self.spawner.output(&tools.adb, &argv, max, timeout).await
    }

    async fn avd_of(&self, serial: &str) -> Option<String> {
        if let Some(avd) = self.avds.lock().get(serial) {
            return Some(avd.clone());
        }
        let out = self
            .adb(serial, &["emu", "avd", "name"], QUICK)
            .await
            .ok()?;
        let avd = out
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && *l != "OK")
            .filter(|l| AVD_RE.is_match(l))?
            .to_string();
        self.avds.lock().insert(serial.to_string(), avd.clone());
        Some(avd)
    }

    async fn info_of(&self, serial: &str) -> (Option<String>, Option<String>) {
        if let Some((at, os, model)) = self.info.lock().get(serial).cloned()
            && at.elapsed() < INFO_CACHE
        {
            return (os, model);
        }
        let out = self
            .shell(
                serial,
                "getprop ro.build.version.release; getprop ro.product.model",
                QUICK,
            )
            .await
            .unwrap_or_default();
        let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
        let os = lines.next().map(|v| format!("Android {v}"));
        let model = lines.next().map(str::to_string);
        self.info.lock().insert(
            serial.to_string(),
            (Instant::now(), os.clone(), model.clone()),
        );
        (os, model)
    }

    async fn resolve_all(&self) -> Result<Vec<Resolved>, PlatformError> {
        let tools = self.tools().await?;
        let listing =
            runner::run_trimmed(self.runner.as_ref(), &tools.adb, &["devices"], QUICK).await?;
        let mut out = Vec::new();
        for entry in parse_adb_devices(&listing) {
            let serial = entry.serial;
            if !SERIAL_RE.is_match(&serial) {
                continue;
            }
            let (os, model) = self.info_of(&serial).await;
            let avd = if serial.starts_with("emulator-") {
                self.avd_of(&serial).await
            } else {
                None
            };
            let (kind, native, name) = match &avd {
                Some(avd) => (
                    DeviceKind::AndroidEmulator,
                    avd.clone(),
                    avd.replace('_', " "),
                ),
                None => (
                    DeviceKind::AndroidDevice,
                    serial.clone(),
                    model
                        .clone()
                        .or(entry.model.clone())
                        .unwrap_or_else(|| serial.clone()),
                ),
            };
            out.push(Resolved {
                summary: DeviceSummary {
                    id: kind.device_id(&native),
                    kind,
                    name,
                    os_version: os,
                    model: model.or(entry.model),
                    state: DeviceState::Booted,
                    capabilities: capabilities(kind),
                    recording: self.is_recording(&serial),
                },
                serial: Some(serial),
                avd,
            });
        }
        if let Some(emulator) = &tools.emulator
            && let Ok(list) =
                runner::run_trimmed(self.runner.as_ref(), emulator, &["-list-avds"], QUICK).await
        {
            for avd in list.lines().map(str::trim).filter(|l| AVD_RE.is_match(l)) {
                if out.iter().any(|r| r.avd.as_deref() == Some(avd)) {
                    continue;
                }
                out.push(Resolved {
                    summary: DeviceSummary {
                        id: DeviceKind::AndroidEmulator.device_id(avd),
                        kind: DeviceKind::AndroidEmulator,
                        name: avd.replace('_', " "),
                        os_version: None,
                        model: None,
                        state: DeviceState::Shutdown,
                        capabilities: capabilities(DeviceKind::AndroidEmulator),
                        recording: false,
                    },
                    serial: None,
                    avd: Some(avd.to_string()),
                });
            }
        }
        out.sort_by(|a, b| {
            b.summary
                .state
                .is_booted()
                .cmp(&a.summary.state.is_booted())
                .then_with(|| {
                    a.summary
                        .name
                        .to_lowercase()
                        .cmp(&b.summary.name.to_lowercase())
                })
        });
        Ok(out)
    }

    async fn resolve(&self, device_id: &str) -> Result<Resolved, PlatformError> {
        match DeviceKind::split_id(device_id) {
            Some((DeviceKind::AndroidEmulator | DeviceKind::AndroidDevice, _)) => {}
            _ => {
                return Err(PlatformError::InvalidInput(format!(
                    "Not an Android device: {device_id}"
                )));
            }
        }
        self.resolve_all()
            .await?
            .into_iter()
            .find(|r| r.summary.id == device_id)
            .ok_or_else(|| PlatformError::InvalidInput(format!("{device_id} is not connected")))
    }

    /// Serial of a running device, for features that need one.
    async fn serial(&self, device_id: &str) -> Result<(String, DeviceSummary), PlatformError> {
        let resolved = self.resolve(device_id).await?;
        match resolved.serial {
            Some(serial) => Ok((serial, resolved.summary)),
            None => Err(PlatformError::InvalidInput(format!(
                "Boot {} first",
                resolved.summary.name
            ))),
        }
    }

    /// Serial of a running device from the last few seconds' lookup; touches and live frames
    /// come many times a second and `adb devices` is slow.
    async fn cached_serial(&self, device_id: &str) -> Result<String, PlatformError> {
        if let Some((at, serial)) = self.serials.lock().get(device_id)
            && at.elapsed() < SERIAL_CACHE
        {
            return Ok(serial.clone());
        }
        let (serial, _) = self.serial(device_id).await?;
        self.serials
            .lock()
            .insert(device_id.to_string(), (Instant::now(), serial.clone()));
        Ok(serial)
    }

    /// True while a recording has not been saved yet, including one Android ended on its own
    /// after three minutes; stopping it then copies the movie.
    fn is_recording(&self, serial: &str) -> bool {
        self.recordings.lock().contains_key(serial)
    }

    async fn stop_recording(&self, serial: &str) -> Result<PathBuf, PlatformError> {
        let Some(mut rec) = self.recordings.lock().remove(serial) else {
            return Err(PlatformError::InvalidInput(
                "This device is not recording".to_string(),
            ));
        };
        // screenrecord finishes the movie on SIGINT; killing adb would leave it unplayable.
        let _ = self
            .shell(
                serial,
                &format!("pkill -INT -f {}", shell_quote(&rec.remote)),
                QUICK,
            )
            .await;
        if tokio::time::timeout(RECORDING_STOP, rec.process.wait())
            .await
            .is_err()
        {
            rec.process.kill().await;
        }
        let local = rec
            .local
            .to_str()
            .ok_or_else(|| {
                PlatformError::InvalidInput("Media path is not valid UTF-8".to_string())
            })?
            .to_string();
        let pulled = self
            .adb(serial, &["pull", rec.remote.as_str(), local.as_str()], SLOW)
            .await;
        let _ = self
            .shell(
                serial,
                &format!("rm -f {}", shell_quote(&rec.remote)),
                QUICK,
            )
            .await;
        pulled?;
        Ok(rec.local)
    }

    async fn run_action(
        &self,
        device_id: &str,
        action: &DeviceAction,
        media: &MediaStore,
    ) -> Result<ActionOutcome, PlatformError> {
        let resolved = self.resolve(device_id).await?;
        let device = &resolved.summary;
        action.check_against(device)?;
        let name = device.name.as_str();
        if matches!(action, DeviceAction::Boot) {
            return self.boot(&resolved).await;
        }
        let serial = resolved
            .serial
            .as_deref()
            .ok_or_else(|| PlatformError::InvalidInput(format!("Boot {name} first")))?;
        match action {
            DeviceAction::Boot => unreachable!("handled above"),
            DeviceAction::Shutdown => {
                if device.kind != DeviceKind::AndroidEmulator {
                    return Err(PlatformError::Unsupported(format!(
                        "Turn {name} off on the device itself"
                    )));
                }
                if self.is_recording(serial) {
                    let _ = self.stop_recording(serial).await;
                }
                self.adb(serial, &["emu", "kill"], QUICK).await?;
                self.avds.lock().remove(serial);
                Ok(ActionOutcome::message(format!("{name} is shutting down")))
            }
            DeviceAction::Screenshot => {
                let png = self
                    .bytes(
                        serial,
                        &["exec-out", "screencap", "-p"],
                        MAX_SCREENSHOT_BYTES,
                        SLOW,
                    )
                    .await?;
                if !png.starts_with(b"\x89PNG") {
                    return Err(PlatformError::Command(format!(
                        "{name} did not return a screenshot"
                    )));
                }
                let path = media.new_file(device_id, MediaKind::Screenshot)?;
                std::fs::write(&path, png)?;
                Ok(ActionOutcome {
                    message: format!("Saved a screenshot of {name}"),
                    file: Some(path),
                })
            }
            DeviceAction::StartRecording => {
                if self.is_recording(serial) {
                    return Err(PlatformError::InvalidInput(format!(
                        "{name} is already recording"
                    )));
                }
                let tools = self.tools().await?;
                let local = media.new_file_as(device_id, MediaKind::Recording, "mp4")?;
                let remote = format!(
                    "{REMOTE_RECORDING_DIR}/streamglass-recording-{}.mp4",
                    uuid::Uuid::new_v4().simple()
                );
                let process = self.spawner.spawn(
                    &tools.adb,
                    &["-s", serial, "shell", "screenrecord", remote.as_str()],
                )?;
                self.recordings.lock().insert(
                    serial.to_string(),
                    Recording {
                        process,
                        local,
                        remote,
                    },
                );
                Ok(ActionOutcome::message(format!(
                    "Recording {name} (Android stops recordings after 3 minutes)"
                )))
            }
            DeviceAction::StopRecording => {
                let path = self.stop_recording(serial).await?;
                if std::fs::metadata(&path).is_ok_and(|m| m.len() > 0) {
                    Ok(ActionOutcome {
                        message: format!("Saved a recording of {name}"),
                        file: Some(path),
                    })
                } else {
                    Err(PlatformError::Command(
                        "The recording stopped before anything was saved".to_string(),
                    ))
                }
            }
            DeviceAction::OpenUrl { url } => {
                let line = format!(
                    "am start -a android.intent.action.VIEW -d {}",
                    shell_quote(url)
                );
                expect_clean(self.shell(serial, &line, QUICK).await?)?;
                Ok(ActionOutcome::message(format!("Opened the link on {name}")))
            }
            DeviceAction::SendPush { bundle_id, payload } => {
                validate_push_payload(payload)?;
                let (title, body) = notification_text(payload, bundle_id);
                let line = format!(
                    "cmd notification post -S bigtext -t {} streamglass {}",
                    shell_quote(&title),
                    shell_quote(&body)
                );
                self.shell(serial, &line, QUICK).await?;
                Ok(ActionOutcome::message(format!(
                    "Posted \"{title}\" as a system notification on {name}. Android apps get \
                     real pushes through Firebase, so this shows the notification, not your \
                     app's push handling"
                )))
            }
            DeviceAction::SetAppearance { appearance } => {
                let night = match appearance {
                    super::Appearance::Dark => "yes",
                    super::Appearance::Light => "no",
                };
                self.shell(serial, &format!("cmd uimode night {night}"), QUICK)
                    .await?;
                Ok(ActionOutcome::message(format!(
                    "{name} is now in {} mode",
                    appearance.as_str()
                )))
            }
            DeviceAction::SetPermission {
                bundle_id,
                service,
                change,
            } => {
                let pkg = shell_quote(bundle_id);
                let mut applied = 0;
                let mut last_error = None;
                for perm in service.android_permissions() {
                    let line = match change {
                        PermissionChange::Grant => format!("pm grant {pkg} {perm}"),
                        PermissionChange::Revoke => format!("pm revoke {pkg} {perm}"),
                        PermissionChange::Reset => format!(
                            "pm revoke {pkg} {perm}; pm clear-permission-flags {pkg} {perm} user-set user-fixed"
                        ),
                    };
                    match self
                        .shell(serial, &line, QUICK)
                        .await
                        .and_then(expect_clean)
                    {
                        Ok(_) => applied += 1,
                        Err(e) => last_error = Some(e),
                    }
                }
                match (applied, last_error) {
                    (0, Some(e)) => Err(e),
                    _ => Ok(ActionOutcome::message(format!(
                        "{}: {} for {bundle_id}",
                        change.label(),
                        service.label()
                    ))),
                }
            }
            DeviceAction::ClearAppData { bundle_id } => {
                let out = self
                    .shell(
                        serial,
                        &format!("pm clear {}", shell_quote(bundle_id)),
                        QUICK,
                    )
                    .await?;
                if out.contains("Success") {
                    Ok(ActionOutcome::message(format!(
                        "Cleared {bundle_id}'s data"
                    )))
                } else {
                    Err(PlatformError::Command(format!(
                        "Could not clear {bundle_id}: {out}"
                    )))
                }
            }
            DeviceAction::LaunchApp { bundle_id } => {
                let out = self
                    .shell(
                        serial,
                        &format!(
                            "monkey -p {} -c android.intent.category.LAUNCHER 1",
                            shell_quote(bundle_id)
                        ),
                        QUICK,
                    )
                    .await?;
                if out.contains("No activities found") {
                    return Err(PlatformError::InvalidInput(format!(
                        "{bundle_id} has no screen to open"
                    )));
                }
                Ok(ActionOutcome::message(format!("Launched {bundle_id}")))
            }
            DeviceAction::TerminateApp { bundle_id } => {
                self.shell(
                    serial,
                    &format!("am force-stop {}", shell_quote(bundle_id)),
                    QUICK,
                )
                .await?;
                Ok(ActionOutcome::message(format!("Stopped {bundle_id}")))
            }
            DeviceAction::SetLocation {
                latitude,
                longitude,
            } => {
                let (lon, lat) = (format!("{longitude:.6}"), format!("{latitude:.6}"));
                self.adb(
                    serial,
                    &["emu", "geo", "fix", lon.as_str(), lat.as_str()],
                    QUICK,
                )
                .await?;
                Ok(ActionOutcome::message(format!(
                    "{name} is now at {lat},{lon}"
                )))
            }
            DeviceAction::ClearLocation => Err(PlatformError::Unsupported(format!(
                "{name} keeps its last location; set another location instead"
            ))),
            DeviceAction::SetContentSize { size } => {
                self.shell(
                    serial,
                    &format!(
                        "settings put system font_scale {}",
                        size.android_font_scale()
                    ),
                    QUICK,
                )
                .await?;
                Ok(ActionOutcome::message(format!(
                    "Text size on {name} is now {}",
                    size.label()
                )))
            }
            DeviceAction::SetHighContrast { enabled } => {
                let value = if *enabled { "1" } else { "0" };
                self.shell(
                    serial,
                    &format!("settings put secure high_text_contrast_enabled {value}"),
                    QUICK,
                )
                .await?;
                Ok(ActionOutcome::message(format!(
                    "High-contrast text is {} on {name}",
                    if *enabled { "on" } else { "off" }
                )))
            }
            DeviceAction::SetAirplaneMode { enabled } => {
                let value = if *enabled { "enable" } else { "disable" };
                self.shell(
                    serial,
                    &format!("cmd connectivity airplane-mode {value}"),
                    QUICK,
                )
                .await?;
                Ok(ActionOutcome::message(format!(
                    "Airplane mode is {} on {name}",
                    if *enabled { "on" } else { "off" }
                )))
            }
            DeviceAction::SetEmulatorNetwork { network } => {
                let (speed, delay) = network.console_values();
                self.adb(serial, &["emu", "network", "speed", speed], QUICK)
                    .await?;
                self.adb(serial, &["emu", "network", "delay", delay], QUICK)
                    .await?;
                Ok(ActionOutcome::message(format!(
                    "{name} now uses a {} connection",
                    network.label()
                )))
            }
            DeviceAction::StartRoute { .. } => Err(PlatformError::Unsupported(format!(
                "{} is not available for {name}",
                action.label()
            ))),
        }
    }

    async fn boot(&self, resolved: &Resolved) -> Result<ActionOutcome, PlatformError> {
        let name = &resolved.summary.name;
        if resolved.serial.is_some() {
            return Ok(ActionOutcome::message(format!("{name} is already running")));
        }
        let (Some(avd), Some(emulator)) = (&resolved.avd, self.tools().await?.emulator) else {
            return Err(PlatformError::Unsupported(
                "The Android Emulator is not installed in this SDK".to_string(),
            ));
        };
        self.spawner
            .launch_detached(&emulator, &["-avd", avd.as_str()])?;
        Ok(ActionOutcome::message(format!("{name} is booting")))
    }

    async fn apps_of(&self, device_id: &str) -> Result<Vec<DeviceApp>, PlatformError> {
        let (serial, _) = self.serial(device_id).await?;
        let out = self.shell(&serial, "pm list packages -3", QUICK).await?;
        Ok(parse_packages(&out))
    }

    async fn stop_all(&self) {
        let serials: Vec<String> = self.recordings.lock().keys().cloned().collect();
        for serial in serials {
            let _ = self.stop_recording(&serial).await;
        }
    }
}

impl DeviceDriver for AndroidDriver {
    fn kinds(&self) -> &'static [DeviceKind] {
        &[DeviceKind::AndroidEmulator, DeviceKind::AndroidDevice]
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<DeviceSummary>, PlatformError>> {
        Box::pin(async move {
            Ok(self
                .resolve_all()
                .await?
                .into_iter()
                .map(|r| r.summary)
                .collect())
        })
    }

    fn apps<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<DeviceApp>, PlatformError>> {
        Box::pin(self.apps_of(device_id))
    }

    fn perform<'a>(
        &'a self,
        device_id: &'a str,
        action: &'a DeviceAction,
        media: &'a MediaStore,
    ) -> BoxFuture<'a, Result<ActionOutcome, PlatformError>> {
        Box::pin(self.run_action(device_id, action, media))
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.stop_all())
    }
}

fn no_adb() -> PlatformError {
    PlatformError::Unsupported(
        "Install Android SDK Platform-Tools (adb) to use Android devices".to_string(),
    )
}

fn capabilities(kind: DeviceKind) -> Vec<Capability> {
    let mut caps: Vec<Capability> = DEVICE_CAPABILITIES
        .into_iter()
        .filter(|c| kind == DeviceKind::AndroidEmulator || *c != Capability::Power)
        .collect();
    if kind == DeviceKind::AndroidEmulator {
        caps.extend(EMULATOR_ONLY);
    }
    caps
}

/// adb shell often exits 0 while printing an error.
fn expect_clean(out: String) -> Result<String, PlatformError> {
    let lower = out.to_lowercase();
    if lower.contains("exception") || lower.starts_with("error") || lower.contains("\nerror") {
        Err(PlatformError::Command(
            out.lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("The device reported an error")
                .trim()
                .to_string(),
        ))
    } else {
        Ok(out)
    }
}

fn clip(text: &str) -> String {
    text.chars().take(NOTIFICATION_TEXT_CHARS).collect()
}

/// Title and body from an APNs-style payload, so one payload works on both platforms.
fn notification_text(payload: &Value, bundle_id: &str) -> (String, String) {
    let alert = payload.get("aps").and_then(|aps| aps.get("alert"));
    let (title, body) = match alert {
        Some(Value::String(body)) => (None, Some(body.clone())),
        Some(Value::Object(alert)) => (
            alert
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_string),
            alert
                .get("body")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        _ => (None, None),
    };
    (
        clip(&title.unwrap_or_else(|| bundle_id.to_string())),
        clip(&body.unwrap_or_else(|| "Test notification from Streamglass".to_string())),
    )
}

pub(super) fn parse_packages(out: &str) -> Vec<DeviceApp> {
    let mut apps: Vec<DeviceApp> = out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("package:"))
        .filter(|pkg| super::actions::validate_bundle_id(pkg).is_ok())
        .map(|pkg| DeviceApp {
            id: format!("app:android:{pkg}"),
            bundle_id: pkg.to_string(),
            name: pkg.to_string(),
            version: None,
            user_installed: true,
            process_name: Some(pkg.to_string()),
        })
        .collect();
    apps.sort_by(|a, b| a.bundle_id.cmp(&b.bundle_id));
    apps
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    use super::super::process::testing::MockSpawner;
    use super::super::{DeviceFamily, DeviceHub, PermissionService};
    use super::*;
    use crate::runner::CommandOutput;
    use crate::runner::testing::MockCommandRunner;

    pub(super) const ADB: &str = "/sdk/platform-tools/adb";
    pub(super) const EMU: &str = "android-emulator:Pixel_8_API_35";

    pub(super) fn runner() -> MockCommandRunner {
        MockCommandRunner::from_sync(|program, args, _| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            if program == "/sdk/emulator/emulator" {
                return Ok(CommandOutput::ok("Pixel_8_API_35\nTablet_API_34\n"));
            }
            Ok(CommandOutput::ok(match args.as_slice() {
                ["devices"] => {
                    "List of devices attached\nemulator-5554\tdevice\nR58M123\tdevice\nZX1\toffline\n"
                }
                [_, "emulator-5554", "emu", "avd", "name"] => "Pixel_8_API_35\nOK",
                [_, "emulator-5554", "shell", line] if line.starts_with("getprop") => {
                    "15\nsdk_gphone64"
                }
                [_, "R58M123", "shell", line] if line.starts_with("getprop") => "14\nSM-S911B",
                [_, _, "shell", "pm list packages -3"] => {
                    "package:com.example.shop\npackage:bad id\n"
                }
                [_, _, "shell", line] if line.starts_with("pm clear") => "Success",
                _ => "",
            }))
        })
    }

    pub(super) fn driver(runner: MockCommandRunner, spawner: Arc<MockSpawner>) -> AndroidDriver {
        AndroidDriver::with_tools(
            Arc::new(runner),
            spawner,
            AndroidTools {
                adb: ADB.into(),
                emulator: Some("/sdk/emulator/emulator".into()),
            },
        )
    }

    fn hub(runner: MockCommandRunner, spawner: Arc<MockSpawner>) -> (DeviceHub, PathBuf) {
        let root = std::env::temp_dir().join(format!("sg-android-{}", uuid::Uuid::new_v4()));
        let hub = DeviceHub::with_services(root.clone(), spawner.clone(), Arc::new(RawPlistStub))
            .with_family(DeviceFamily::complete(Arc::new(driver(runner, spawner))));
        (hub, root)
    }

    struct RawPlistStub;

    impl super::super::PlistFormatter for RawPlistStub {
        fn format<'a>(&'a self, _file: &'a Path) -> BoxFuture<'a, Result<String, PlatformError>> {
            Box::pin(async { Ok(String::new()) })
        }
    }

    fn shells(runner: &MockCommandRunner) -> Vec<String> {
        runner
            .argvs()
            .into_iter()
            .filter(|a| a.get(3).map(String::as_str) == Some("shell"))
            .filter(|a| !a[4].starts_with("getprop"))
            .map(|a| a[4].clone())
            .collect()
    }

    fn input_runner() -> MockCommandRunner {
        MockCommandRunner::from_sync(|_, args, _| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            Ok(CommandOutput::ok(match args.as_slice() {
                ["devices"] => "List of devices attached\nemulator-5554\tdevice\n",
                [_, _, "emu", "avd", "name"] => "Pixel_8_API_35\nOK",
                [_, _, "shell", "wm size"] => "Physical size: 1000x2000",
                [_, _, "shell", "settings get system user_rotation"] => "3",
                [_, _, "shell", line] if line.starts_with("getprop") => "15\nsdk_gphone64",
                _ => "",
            }))
        })
    }

    #[tokio::test]
    async fn touches_become_pixel_positions_on_the_device() {
        let runner = input_runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        hub.tap(EMU, super::super::ScreenPoint::new(0.5, 0.25))
            .await
            .unwrap();
        hub.drag(
            EMU,
            super::super::ScreenPoint::new(0.5, 0.8),
            super::super::ScreenPoint::new(0.5, 0.2),
            10,
        )
        .await
        .unwrap();
        hub.type_text(EMU, "hi there").await.unwrap();
        hub.press_key(EMU, super::super::DeviceKey::Back)
            .await
            .unwrap();
        hub.press_key(EMU, super::super::DeviceKey::RotateRight)
            .await
            .unwrap();
        let lines = shells(&runner);
        assert!(lines.contains(&"input tap 500 500".to_string()));
        assert!(lines.contains(&"input swipe 500 1600 500 400 80".to_string()));
        assert!(lines.contains(&"input text 'hi%sthere'".to_string()));
        assert!(lines.contains(&"input keyevent 4".to_string()));
        assert!(lines.contains(&"settings put system user_rotation 0".to_string()));
        assert!(hub.type_text(EMU, "line\nbreak").await.is_err());
        assert_eq!(
            hub.input_support(EMU).await.unwrap(),
            super::super::InputSupport::Ready
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn repeated_touches_reuse_the_device_and_screen_size() {
        let runner = input_runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        for _ in 0..3 {
            hub.tap(EMU, super::super::ScreenPoint::new(0.5, 0.5))
                .await
                .unwrap();
        }
        let argvs = runner.argvs();
        let count = |word: &str| argvs.iter().filter(|a| a.iter().any(|w| w == word)).count();
        assert_eq!(count("devices"), 1);
        assert_eq!(
            shells(&runner).iter().filter(|l| *l == "wm size").count(),
            1
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn the_layout_dump_is_a_unique_file_outside_shared_storage_and_removed() {
        let runner = MockCommandRunner::from_sync(|program, args, _| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            if program == "/sdk/emulator/emulator" {
                return Ok(CommandOutput::ok("Pixel_8_API_35\n"));
            }
            Ok(CommandOutput::ok(match args.as_slice() {
                ["devices"] => "List of devices attached\nemulator-5554\tdevice\n",
                [_, "emulator-5554", "emu", "avd", "name"] => "Pixel_8_API_35\nOK",
                [_, _, "shell", line] if line.starts_with("cat ") => {
                    "<hierarchy rotation=\"0\"><node index=\"0\" text=\"\" resource-id=\"\" class=\"android.widget.FrameLayout\" content-desc=\"\" clickable=\"false\" bounds=\"[0,0][1080,2400]\" /></hierarchy>"
                }
                [_, _, "shell", "wm density"] => "Physical density: 420",
                _ => "",
            }))
        });
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        hub.view_tree(EMU).await.unwrap();
        let lines = shells(&runner);
        let dump = lines
            .iter()
            .find(|l| l.starts_with("uiautomator dump "))
            .unwrap();
        let path = dump.trim_start_matches("uiautomator dump ");
        assert!(path.starts_with("/data/local/tmp/streamglass-window-"));
        assert!(!lines.iter().any(|l| l.contains("/sdcard")));
        assert!(lines.contains(&format!("rm -f {path}")));
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn live_frames_are_returned_in_memory() {
        let spawner = Arc::new(MockSpawner::default());
        *spawner.output_bytes.lock() = b"\x89PNGframe".to_vec();
        let (hub, root) = hub(runner(), spawner);
        assert_eq!(hub.mirror_frame(EMU).await.unwrap(), b"\x89PNGframe");
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn typed_symbols_are_quoted_once() {
        let runner = input_runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        hub.type_text(EMU, "a&b c").await.unwrap();
        assert!(shells(&runner).contains(&"input text 'a&b%sc'".to_string()));
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn a_recording_ended_by_android_is_still_copied_as_mp4() {
        let runner = runner();
        let spawner = Arc::new(MockSpawner::default());
        let (hub, root) = hub(runner.clone(), spawner.clone());
        hub.perform(EMU, &DeviceAction::StartRecording)
            .await
            .unwrap();
        let spawned = spawner.spawned.lock()[0].clone();
        let remote = spawned.last().unwrap().clone();
        assert!(remote.starts_with("/data/local/tmp/streamglass-recording-"));
        spawner.killed.store(true, Ordering::SeqCst);
        assert!(hub.catalog().await.device(EMU).unwrap().recording);
        let _ = hub.perform(EMU, &DeviceAction::StopRecording).await;
        let argvs = runner.argvs();
        let pull = argvs
            .iter()
            .find(|a| a.contains(&"pull".to_string()))
            .expect("the movie is pulled");
        assert_eq!(pull[4], remote);
        assert!(pull[5].ends_with(".mp4"));
        assert!(
            shells(&runner)
                .iter()
                .any(|l| l.starts_with("pkill -INT -f ") && l.contains(&remote))
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn an_apps_use_is_read_from_the_device() {
        let runner = MockCommandRunner::from_sync(|_, args, _| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            Ok(CommandOutput::ok(match args.as_slice() {
                ["devices"] => "List of devices attached\nemulator-5554\tdevice\n",
                [_, _, "emu", "avd", "name"] => "Pixel_8_API_35\nOK",
                [_, _, "shell", "pidof com.example.app"] => "4242",
                [_, _, "shell", "dumpsys meminfo com.example.app"] => {
                    "        TOTAL    2048    100     0     0    4000    0    0    0\n"
                }
                [_, _, "shell", "top -b -n 1 -p 4242"] => {
                    "  PID USER PR NI VIRT RES SHR S[%CPU] %MEM TIME+ ARGS\n 4242 u0 10 0 1G 1M 1M S 25.0 1.0 0:01 x\n"
                }
                [_, _, "shell", "dumpsys gfxinfo com.example.app"] => "Janky frames: 10 (20.00%)\n",
                [_, _, "shell", line] if line.starts_with("getprop") => "15\nsdk_gphone64",
                _ => "",
            }))
        });
        let (hub, root) = hub(runner, Arc::new(MockSpawner::default()));
        let sample = hub.profile(EMU, "com.example.app").await.unwrap();
        assert_eq!(sample.memory_bytes, 2048 * 1024);
        assert!((sample.cpu_percent - 25.0).abs() < 0.01);
        assert_eq!(sample.smooth_percent, Some(80.0));
        assert!(hub.profile(EMU, "bad id;").await.is_err());
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn an_app_that_is_not_running_says_so_in_plain_words() {
        let (hub, root) = hub(input_runner(), Arc::new(MockSpawner::default()));
        let error = hub.profile(EMU, "com.example.app").await.unwrap_err();
        assert!(error.to_string().contains("Open the app"));
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn lists_running_and_shut_down_devices() {
        let (hub, root) = hub(runner(), Arc::new(MockSpawner::default()));
        let catalog = hub.catalog().await;
        let ids: Vec<&str> = catalog.devices.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                EMU,
                "android-device:R58M123",
                "android-emulator:Tablet_API_34"
            ]
        );
        let emu = catalog.device(EMU).unwrap();
        assert_eq!(emu.name, "Pixel 8 API 35");
        assert_eq!(emu.os_version.as_deref(), Some("Android 15"));
        assert!(emu.supports(Capability::Location) && emu.supports(Capability::Logs));
        let phone = catalog.device("android-device:R58M123").unwrap();
        assert_eq!(phone.name, "SM-S911B");
        assert!(!phone.supports(Capability::Location) && !phone.supports(Capability::Power));
        assert_eq!(
            catalog
                .device("android-emulator:Tablet_API_34")
                .unwrap()
                .state,
            DeviceState::Shutdown
        );
        assert_eq!(catalog.sources.len(), 2);
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn actions_are_quoted_shell_lines() {
        let runner = runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        for action in [
            DeviceAction::OpenUrl {
                url: "myapp://trip?id=1&x='y'".into(),
            },
            DeviceAction::SetPermission {
                bundle_id: "com.example.shop".into(),
                service: PermissionService::Camera,
                change: PermissionChange::Grant,
            },
            DeviceAction::ClearAppData {
                bundle_id: "com.example.shop".into(),
            },
            DeviceAction::SetAppearance {
                appearance: super::super::Appearance::Dark,
            },
            DeviceAction::SendPush {
                bundle_id: "com.example.shop".into(),
                payload: json!({"aps": {"alert": {"title": "Sale", "body": "50% off"}}}),
            },
        ] {
            hub.perform(EMU, &action).await.unwrap();
        }
        assert_eq!(
            shells(&runner),
            vec![
                "am start -a android.intent.action.VIEW -d 'myapp://trip?id=1&x='\\''y'\\'''",
                "pm grant 'com.example.shop' android.permission.CAMERA",
                "pm clear 'com.example.shop'",
                "cmd uimode night yes",
                "cmd notification post -S bigtext -t 'Sale' streamglass '50% off'",
            ]
        );
        hub.perform(
            EMU,
            &DeviceAction::SetLocation {
                latitude: -8.65,
                longitude: 115.2167,
            },
        )
        .await
        .unwrap();
        assert!(
            runner
                .argvs()
                .iter()
                .any(|a| a.len() > 3 && a[3..] == ["emu", "geo", "fix", "115.216700", "-8.650000"])
        );
        let phone_location = hub
            .perform(
                "android-device:R58M123",
                &DeviceAction::SetLocation {
                    latitude: 1.0,
                    longitude: 1.0,
                },
            )
            .await;
        assert!(matches!(phone_location, Err(PlatformError::Unsupported(_))));
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn screenshot_uses_exec_out_and_boot_launches_the_emulator() {
        let spawner = Arc::new(MockSpawner::default());
        *spawner.output_bytes.lock() = b"\x89PNGdata".to_vec();
        let (hub, root) = hub(runner(), spawner.clone());
        let shot = hub.perform(EMU, &DeviceAction::Screenshot).await.unwrap();
        assert_eq!(std::fs::read(shot.file.unwrap()).unwrap(), b"\x89PNGdata");
        assert_eq!(
            spawner.outputs.lock()[0][3..],
            ["exec-out", "screencap", "-p"]
        );
        hub.perform("android-emulator:Tablet_API_34", &DeviceAction::Boot)
            .await
            .unwrap();
        assert_eq!(
            spawner.launched.lock()[0],
            vec!["/sdk/emulator/emulator", "-avd", "Tablet_API_34"]
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn packages_and_notifications_parse() {
        let apps = parse_packages("package:com.b\npackage:com.a_x\npackage:$(x)\n");
        assert_eq!(
            apps.iter()
                .map(|a| a.bundle_id.as_str())
                .collect::<Vec<_>>(),
            vec!["com.a_x", "com.b"]
        );
        assert_eq!(apps[0].id, "app:android:com.a_x");
        assert_eq!(
            notification_text(&json!({"aps": {"alert": "Hi"}}), "com.a"),
            ("com.a".to_string(), "Hi".to_string())
        );
        assert!(expect_clean("Exception occurred while executing 'grant'".into()).is_err());
        assert!(expect_clean("Success".into()).is_ok());
    }
}
