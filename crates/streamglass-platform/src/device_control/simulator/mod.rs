//! iOS simulators through `xcrun simctl`. Logs, storage and view inspection live in
//! submodules, each implementing one feature trait.

mod input;
mod profile;
pub use input::IDB_MISSING;

use input::IdbSource;
mod inspect;
mod logs;
mod storage;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use regex::Regex;
use serde::Deserialize;

use super::actions::validate_push_payload;
use super::plist::{self, Plist};
use super::{
    ActionOutcome, Capability, DeviceAction, DeviceApp, DeviceDriver, DeviceKind, DeviceState,
    DeviceSummary, MediaKind, MediaStore, ProcessSpawner, RunningProcess,
};
use crate::runner::{self, BoxFuture, CommandRunner, PlatformError};

const XCRUN: &str = "/usr/bin/xcrun";
const QUICK: Duration = Duration::from_secs(20);
const DEVICE_CACHE: Duration = Duration::from_secs(5);
const SLOW: Duration = Duration::from_secs(120);
const RECORDING_STOP: Duration = Duration::from_secs(15);
const APP_DATA_DIRS: [&str; 3] = ["Documents", "Library", "tmp"];

static UDID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$")
        .expect("valid udid regex")
});

const CAPABILITIES: [Capability; 13] = [
    Capability::Power,
    Capability::Screenshot,
    Capability::Recording,
    Capability::OpenUrl,
    Capability::Push,
    Capability::Appearance,
    Capability::Permissions,
    Capability::ClearData,
    Capability::AppLifecycle,
    Capability::ListApps,
    Capability::Location,
    Capability::LocationRoute,
    Capability::Accessibility,
];

struct Recording {
    process: Box<dyn RunningProcess>,
    path: PathBuf,
}

pub struct SimulatorDriver {
    runner: Arc<dyn CommandRunner>,
    spawner: Arc<dyn ProcessSpawner>,
    recordings: Mutex<HashMap<String, Recording>>,
    idb: IdbSource,
    known: Mutex<HashMap<String, (Instant, DeviceSummary)>>,
    sizes: Mutex<HashMap<String, (u32, u32)>>,
}

impl std::fmt::Debug for SimulatorDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimulatorDriver")
            .field("recordings", &self.recordings.lock().len())
            .finish_non_exhaustive()
    }
}

impl SimulatorDriver {
    #[must_use]
    pub fn new(runner: Arc<dyn CommandRunner>, spawner: Arc<dyn ProcessSpawner>) -> Self {
        Self {
            runner,
            spawner,
            recordings: Mutex::new(HashMap::new()),
            idb: IdbSource::default(),
            known: Mutex::new(HashMap::new()),
            sizes: Mutex::new(HashMap::new()),
        }
    }

    /// Driver that uses the given `idb` (or none) instead of searching for it.
    #[must_use]
    pub fn with_idb(mut self, idb: Option<String>) -> Self {
        self.idb = IdbSource::Fixed(idb);
        self
    }

    async fn simctl(&self, args: &[&str], timeout: Duration) -> Result<String, PlatformError> {
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push("simctl");
        argv.extend_from_slice(args);
        runner::run_trimmed(self.runner.as_ref(), XCRUN, &argv, timeout).await
    }

    async fn devices(&self) -> Result<Vec<DeviceSummary>, PlatformError> {
        let json = self
            .simctl(&["list", "devices", "available", "--json"], QUICK)
            .await?;
        let mut devices = parse_devices(&json)?;
        for device in &mut devices {
            if let Some((_, udid)) = DeviceKind::split_id(&device.id) {
                device.recording = self.is_recording(udid);
            }
        }
        Ok(devices)
    }

    /// The booted simulator behind a device id.
    async fn booted(&self, device_id: &str) -> Result<DeviceSummary, PlatformError> {
        let device = self.device(udid_of(device_id)?).await?;
        if device.state.is_booted() {
            Ok(device)
        } else {
            Err(PlatformError::InvalidInput(format!(
                "Boot {} first",
                device.name
            )))
        }
    }

    /// Like `booted`, but trusts an answer from the last few seconds: a live screen asks many
    /// times a second and the device list is slow to read.
    async fn known_booted(&self, device_id: &str) -> Result<DeviceSummary, PlatformError> {
        let udid = udid_of(device_id)?.to_string();
        if let Some((at, device)) = self.known.lock().get(&udid)
            && at.elapsed() < DEVICE_CACHE
        {
            return Ok(device.clone());
        }
        let device = self.booted(device_id).await?;
        self.known
            .lock()
            .insert(udid, (Instant::now(), device.clone()));
        Ok(device)
    }

    async fn device(&self, udid: &str) -> Result<DeviceSummary, PlatformError> {
        if !UDID_RE.is_match(udid) {
            return Err(PlatformError::InvalidInput(format!(
                "Invalid simulator id: {udid}"
            )));
        }
        self.devices()
            .await?
            .into_iter()
            .find(|d| {
                DeviceKind::split_id(&d.id).is_some_and(|(_, u)| u.eq_ignore_ascii_case(udid))
            })
            .ok_or_else(|| PlatformError::InvalidInput(format!("No simulator with id {udid}")))
    }

    fn is_recording(&self, udid: &str) -> bool {
        let mut recordings = self.recordings.lock();
        let exited = match recordings.get_mut(udid) {
            Some(rec) => rec.process.has_exited(),
            None => return false,
        };
        if exited {
            recordings.remove(udid);
        }
        !exited
    }

    async fn stop_recording(&self, udid: &str) -> Result<PathBuf, PlatformError> {
        let Some(mut rec) = self.recordings.lock().remove(udid) else {
            return Err(PlatformError::InvalidInput(
                "This simulator is not recording".to_string(),
            ));
        };
        // simctl finishes writing the movie on SIGINT; a plain kill leaves it unplayable.
        if let Some(pid) = rec.process.pid() {
            let pid = pid.to_string();
            let _ = self.runner.run("/bin/kill", &["-INT", &pid]).await;
        }
        if tokio::time::timeout(RECORDING_STOP, rec.process.wait())
            .await
            .is_err()
        {
            rec.process.kill().await;
        }
        Ok(rec.path)
    }

    async fn apps_of(&self, udid: &str) -> Result<Vec<DeviceApp>, PlatformError> {
        let device = self.device(udid).await?;
        if !device.state.is_booted() {
            return Err(PlatformError::InvalidInput(format!(
                "Boot {} to see its apps",
                device.name
            )));
        }
        let udid = native(&device);
        let text = self.simctl(&["listapps", udid], QUICK).await?;
        parse_apps(&text)
    }

    async fn run_action(
        &self,
        udid: &str,
        action: &DeviceAction,
        media: &MediaStore,
    ) -> Result<ActionOutcome, PlatformError> {
        let device = self.device(udid).await?;
        action.check_against(&device)?;
        let udid = native(&device);
        let name = device.name.as_str();
        match action {
            DeviceAction::Boot => {
                if device.state != DeviceState::Booted {
                    match self.simctl(&["boot", udid], SLOW).await {
                        Ok(_) => {}
                        Err(e) if e.combined_text().contains("current state: Booted") => {}
                        Err(e) => return Err(e),
                    }
                }
                let _ = runner::run_trimmed(
                    self.runner.as_ref(),
                    "/usr/bin/open",
                    &["-a", "Simulator", "--args", "-CurrentDeviceUDID", udid],
                    QUICK,
                )
                .await;
                Ok(ActionOutcome::message(format!("{name} is booting")))
            }
            DeviceAction::Shutdown => {
                if self.is_recording(udid) {
                    self.stop_recording(udid).await?;
                }
                match self.simctl(&["shutdown", udid], SLOW).await {
                    Ok(_) => {}
                    Err(e) if e.combined_text().contains("current state: Shutdown") => {}
                    Err(e) => return Err(e),
                }
                Ok(ActionOutcome::message(format!("{name} shut down")))
            }
            DeviceAction::Screenshot => {
                let path = media.new_file(&device.id, MediaKind::Screenshot)?;
                let target = path_arg(&path)?;
                self.simctl(&["io", udid, "screenshot", "--type=png", target], QUICK)
                    .await?;
                Ok(ActionOutcome {
                    message: format!("Saved a screenshot of {name}"),
                    file: Some(path),
                })
            }
            DeviceAction::StartRecording => {
                if self.is_recording(udid) {
                    return Err(PlatformError::InvalidInput(format!(
                        "{name} is already recording"
                    )));
                }
                let path = media.new_file(&device.id, MediaKind::Recording)?;
                let target = path_arg(&path)?;
                let process = self.spawner.spawn(
                    XCRUN,
                    &[
                        "simctl",
                        "io",
                        udid,
                        "recordVideo",
                        "--codec=h264",
                        "--force",
                        target,
                    ],
                )?;
                self.recordings
                    .lock()
                    .insert(udid.to_string(), Recording { process, path });
                Ok(ActionOutcome::message(format!("Recording {name}")))
            }
            DeviceAction::StopRecording => {
                let path = self.stop_recording(udid).await?;
                let saved = std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
                if saved {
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
                self.simctl(&["openurl", udid, url.as_str()], QUICK).await?;
                Ok(ActionOutcome::message(format!("Opened the link on {name}")))
            }
            DeviceAction::SendPush { bundle_id, payload } => {
                let bytes = validate_push_payload(payload)?;
                let file = media.scratch_file("apns")?;
                std::fs::write(&file, bytes)?;
                let result = match path_arg(&file) {
                    Ok(target) => {
                        self.simctl(&["push", udid, bundle_id.as_str(), target], QUICK)
                            .await
                    }
                    Err(e) => Err(e),
                };
                let _ = std::fs::remove_file(&file);
                result?;
                Ok(ActionOutcome::message(format!(
                    "Sent a push notification to {bundle_id}"
                )))
            }
            DeviceAction::SetAppearance { appearance } => {
                self.simctl(&["ui", udid, "appearance", appearance.as_str()], QUICK)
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
                self.simctl(
                    &[
                        "privacy",
                        udid,
                        change.as_str(),
                        service.as_str(),
                        bundle_id.as_str(),
                    ],
                    QUICK,
                )
                .await?;
                Ok(ActionOutcome::message(format!(
                    "{}: {} for {bundle_id}",
                    change.label(),
                    service.label()
                )))
            }
            DeviceAction::ClearAppData { bundle_id } => {
                let _ = self
                    .simctl(&["terminate", udid, bundle_id.as_str()], QUICK)
                    .await;
                let container = self
                    .simctl(
                        &["get_app_container", udid, bundle_id.as_str(), "data"],
                        QUICK,
                    )
                    .await?;
                let container = checked_container(Path::new(&container), udid)?;
                // Preferences go through cfprefsd so its cache does not write them back.
                let _ = self
                    .simctl(
                        &["spawn", udid, "defaults", "delete", bundle_id.as_str()],
                        QUICK,
                    )
                    .await;
                let removed = clear_container(&container).await?;
                Ok(ActionOutcome::message(format!(
                    "Cleared {bundle_id}'s data ({removed} items removed)"
                )))
            }
            DeviceAction::LaunchApp { bundle_id } => {
                self.simctl(&["launch", udid, bundle_id.as_str()], QUICK)
                    .await?;
                Ok(ActionOutcome::message(format!("Launched {bundle_id}")))
            }
            DeviceAction::SetLocation {
                latitude,
                longitude,
            } => {
                let point = super::Coordinate {
                    latitude: *latitude,
                    longitude: *longitude,
                }
                .pair();
                self.simctl(&["location", udid, "set", &point], QUICK)
                    .await?;
                Ok(ActionOutcome::message(format!("{name} is now at {point}")))
            }
            DeviceAction::ClearLocation => {
                self.simctl(&["location", udid, "clear"], QUICK).await?;
                Ok(ActionOutcome::message(format!(
                    "{name} uses its default location again"
                )))
            }
            DeviceAction::StartRoute {
                waypoints,
                speed_kmh,
            } => {
                let speed = format!("--speed={:.2}", speed_kmh / 3.6);
                let points: Vec<String> = waypoints.iter().map(|p| p.pair()).collect();
                let mut args = vec!["location", udid, "start", speed.as_str()];
                args.extend(points.iter().map(String::as_str));
                self.simctl(&args, QUICK).await?;
                Ok(ActionOutcome::message(format!(
                    "{name} is following a {}-point route at {speed_kmh:.0} km/h",
                    points.len()
                )))
            }
            DeviceAction::SetContentSize { size } => {
                self.simctl(&["ui", udid, "content_size", size.as_str()], QUICK)
                    .await?;
                Ok(ActionOutcome::message(format!(
                    "Text size on {name} is now {}",
                    size.label()
                )))
            }
            DeviceAction::SetHighContrast { enabled } => {
                let value = if *enabled { "enabled" } else { "disabled" };
                self.simctl(&["ui", udid, "increase_contrast", value], QUICK)
                    .await?;
                Ok(ActionOutcome::message(format!(
                    "Increased contrast is {} on {name}",
                    if *enabled { "on" } else { "off" }
                )))
            }
            DeviceAction::SetAirplaneMode { .. } | DeviceAction::SetEmulatorNetwork { .. } => {
                Err(PlatformError::Unsupported(format!(
                    "{} is not available for {name}",
                    action.label()
                )))
            }
            DeviceAction::TerminateApp { bundle_id } => {
                match self
                    .simctl(&["terminate", udid, bundle_id.as_str()], QUICK)
                    .await
                {
                    Ok(_) => Ok(ActionOutcome::message(format!("Stopped {bundle_id}"))),
                    Err(e) if e.combined_text().contains("found nothing to terminate") => Ok(
                        ActionOutcome::message(format!("{bundle_id} was not running")),
                    ),
                    Err(e) => Err(e),
                }
            }
        }
    }

    async fn stop_all(&self) {
        let udids: Vec<String> = self.recordings.lock().keys().cloned().collect();
        for udid in udids {
            let _ = self.stop_recording(&udid).await;
        }
    }
}

impl DeviceDriver for SimulatorDriver {
    fn kinds(&self) -> &'static [DeviceKind] {
        &[DeviceKind::IosSimulator]
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<DeviceSummary>, PlatformError>> {
        Box::pin(self.devices())
    }

    fn apps<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<DeviceApp>, PlatformError>> {
        Box::pin(async move { self.apps_of(udid_of(device_id)?).await })
    }

    fn perform<'a>(
        &'a self,
        device_id: &'a str,
        action: &'a DeviceAction,
        media: &'a MediaStore,
    ) -> BoxFuture<'a, Result<ActionOutcome, PlatformError>> {
        Box::pin(async move { self.run_action(udid_of(device_id)?, action, media).await })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.stop_all())
    }
}

fn udid_of(device_id: &str) -> Result<&str, PlatformError> {
    match DeviceKind::split_id(device_id) {
        Some((DeviceKind::IosSimulator, udid)) => Ok(udid),
        _ => Err(PlatformError::InvalidInput(format!(
            "Not an iOS simulator: {device_id}"
        ))),
    }
}

fn native(device: &DeviceSummary) -> &str {
    DeviceKind::split_id(&device.id).map_or("", |(_, udid)| udid)
}

fn path_arg(path: &Path) -> Result<&str, PlatformError> {
    path.to_str()
        .ok_or_else(|| PlatformError::InvalidInput("Media path is not valid UTF-8".to_string()))
}

#[derive(Deserialize)]
struct SimctlList {
    devices: BTreeMap<String, Vec<SimctlDevice>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SimctlDevice {
    udid: String,
    name: String,
    state: String,
    #[serde(default = "default_true")]
    is_available: bool,
    device_type_identifier: Option<String>,
}

fn default_true() -> bool {
    true
}

/// iOS and iPadOS simulators from `simctl list devices --json`, booted first, newest OS next.
pub(super) fn parse_devices(json: &str) -> Result<Vec<DeviceSummary>, PlatformError> {
    let list: SimctlList = serde_json::from_str(json)?;
    let mut devices = Vec::new();
    for (runtime, entries) in list.devices {
        let Some(os) = runtime_version(&runtime) else {
            continue;
        };
        for entry in entries {
            if !entry.is_available || !UDID_RE.is_match(&entry.udid) {
                continue;
            }
            devices.push(DeviceSummary {
                id: DeviceKind::IosSimulator.device_id(&entry.udid),
                kind: DeviceKind::IosSimulator,
                name: entry.name,
                os_version: Some(os.clone()),
                model: entry.device_type_identifier.as_deref().and_then(model_name),
                state: parse_state(&entry.state),
                capabilities: CAPABILITIES.to_vec(),
                recording: false,
            });
        }
    }
    devices.sort_by(|a, b| {
        b.state
            .is_booted()
            .cmp(&a.state.is_booted())
            .then_with(|| version_key(&b.os_version).cmp(&version_key(&a.os_version)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(devices)
}

fn runtime_version(runtime: &str) -> Option<String> {
    let tail = runtime.rsplit('.').next()?;
    let (platform, version) = tail.split_once('-')?;
    (platform == "iOS").then(|| format!("iOS {}", version.replace('-', ".")))
}

fn model_name(identifier: &str) -> Option<String> {
    let tail = identifier.rsplit('.').next()?;
    (!tail.is_empty()).then(|| tail.replace('-', " "))
}

fn version_key(version: &Option<String>) -> Vec<u32> {
    version
        .as_deref()
        .and_then(|v| v.split_whitespace().last())
        .map(|v| v.split('.').filter_map(|p| p.parse().ok()).collect())
        .unwrap_or_default()
}

fn parse_state(state: &str) -> DeviceState {
    match state {
        "Booted" => DeviceState::Booted,
        "Booting" => DeviceState::Booting,
        "Shutdown" => DeviceState::Shutdown,
        "Shutting Down" => DeviceState::ShuttingDown,
        _ => DeviceState::Unknown,
    }
}

/// Installed apps from `simctl listapps`, user apps first.
pub(super) fn parse_apps(text: &str) -> Result<Vec<DeviceApp>, PlatformError> {
    let root = plist::parse(text)
        .map_err(|e| PlatformError::Command(format!("Could not read the app list: {e}")))?;
    let Some(entries) = root.as_dict() else {
        return Ok(Vec::new());
    };
    let text_of = |app: &Plist, key: &str| {
        app.get(key)
            .and_then(Plist::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let mut apps: Vec<DeviceApp> = entries
        .iter()
        .filter(|(bundle_id, _)| super::actions::validate_bundle_id(bundle_id).is_ok())
        .map(|(bundle_id, app)| DeviceApp {
            id: format!("app:ios-simulator:{bundle_id}"),
            bundle_id: bundle_id.clone(),
            name: text_of(app, "CFBundleDisplayName")
                .or_else(|| text_of(app, "CFBundleName"))
                .unwrap_or_else(|| bundle_id.clone()),
            version: text_of(app, "CFBundleShortVersionString"),
            user_installed: text_of(app, "ApplicationType").as_deref() == Some("User"),
            process_name: text_of(app, "CFBundleExecutable"),
        })
        .collect();
    apps.sort_by(|a, b| {
        b.user_installed
            .cmp(&a.user_installed)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(apps)
}

/// The app's data container, only if it sits inside this simulator's own app data folder.
pub(super) fn checked_container(path: &Path, udid: &str) -> Result<PathBuf, PlatformError> {
    let refuse = || {
        PlatformError::InvalidInput(format!(
            "Refusing to clear an unexpected folder: {}",
            path.display()
        ))
    };
    if !path.is_absolute() {
        return Err(refuse());
    }
    let canonical = std::fs::canonicalize(path)?;
    let text = canonical.to_str().ok_or_else(refuse)?;
    let marker = format!("/CoreSimulator/Devices/{udid}/data/Containers/Data/Application/");
    let (_, rest) = text.split_once(&marker).ok_or_else(refuse)?;
    if rest.is_empty() || rest.contains('/') || !canonical.is_dir() {
        return Err(refuse());
    }
    Ok(canonical)
}

/// Empty the app's Documents, Library and tmp folders, keeping the folders and the
/// container's own metadata.
pub(super) async fn clear_container(container: &Path) -> Result<usize, PlatformError> {
    let mut removed = 0;
    let root = tokio::fs::canonicalize(container).await?;
    for dir in APP_DATA_DIRS {
        let top = container.join(dir);
        match tokio::fs::symlink_metadata(&top).await {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(PlatformError::InvalidInput(format!(
                    "Refusing to clear {dir}: it is not a plain folder inside the app's container"
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        }
        if !tokio::fs::canonicalize(&top).await?.starts_with(&root) {
            return Err(PlatformError::InvalidInput(format!(
                "Refusing to clear {dir}: it points outside the app's container"
            )));
        }
        let mut entries = tokio::fs::read_dir(&top).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let meta = tokio::fs::symlink_metadata(&path).await?;
            if meta.is_dir() {
                tokio::fs::remove_dir_all(&path).await?;
            } else {
                tokio::fs::remove_file(&path).await?;
            }
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    use super::super::process::testing::MockSpawner;
    use super::super::{
        DeviceHub, DeviceKey, InputSupport, PermissionChange, PermissionService, ScreenPoint,
    };
    use super::*;
    use crate::runner::CommandOutput;
    use crate::runner::testing::MockCommandRunner;

    const BOOTED: &str = "6F9A1C2D-0000-4E8B-9A11-1234567890AB";
    const SHUTDOWN: &str = "1B2C3D4E-1111-4E8B-9A11-1234567890AB";

    fn list_json() -> String {
        json!({
            "devices": {
                "com.apple.CoreSimulator.SimRuntime.iOS-17-5": [{
                    "udid": SHUTDOWN, "name": "iPhone 15", "state": "Shutdown",
                    "isAvailable": true,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-15"
                }],
                "com.apple.CoreSimulator.SimRuntime.iOS-18-2": [{
                    "udid": BOOTED, "name": "iPhone 16 Pro", "state": "Booted",
                    "isAvailable": true,
                    "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-16-Pro"
                }],
                "com.apple.CoreSimulator.SimRuntime.watchOS-11-0": [{
                    "udid": "2B2C3D4E-1111-4E8B-9A11-1234567890AB", "name": "Watch",
                    "state": "Booted", "isAvailable": true
                }]
            }
        })
        .to_string()
    }

    fn hub(runner: MockCommandRunner, spawner: Arc<MockSpawner>) -> (DeviceHub, PathBuf) {
        let root = std::env::temp_dir().join(format!("sg-sim-{}", uuid::Uuid::new_v4()));
        let hub = DeviceHub::new(root.clone()).with_family(super::super::DeviceFamily::complete(
            Arc::new(SimulatorDriver::new(Arc::new(runner), spawner)),
        ));
        (hub, root)
    }

    fn runner() -> MockCommandRunner {
        let list = list_json();
        MockCommandRunner::from_sync(move |_, args, _| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match args.as_slice() {
                ["simctl", "list", ..] => Ok(CommandOutput::ok(list.clone())),
                ["simctl", "io", _, "screenshot", _, path] => {
                    std::fs::write(path, b"png").unwrap();
                    Ok(CommandOutput::ok(""))
                }
                ["simctl", "terminate", ..] => Ok(CommandOutput::err("found nothing to terminate")),
                _ => Ok(CommandOutput::ok("")),
            }
        })
    }

    fn hub_with_idb(runner: MockCommandRunner, idb: Option<&str>) -> (DeviceHub, PathBuf) {
        let root = std::env::temp_dir().join(format!("sg-sim-{}", uuid::Uuid::new_v4()));
        let driver = SimulatorDriver::new(Arc::new(runner), Arc::new(MockSpawner::default()))
            .with_idb(idb.map(str::to_string));
        let hub = DeviceHub::new(root.clone())
            .with_family(super::super::DeviceFamily::complete(Arc::new(driver)));
        (hub, root)
    }

    fn idb_runner() -> MockCommandRunner {
        let list = list_json();
        MockCommandRunner::from_sync(move |program, args, _| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match (program, args.as_slice()) {
                (_, ["simctl", "list", ..]) => Ok(CommandOutput::ok(list.clone())),
                ("/fake/idb", ["describe", ..]) => Ok(CommandOutput::ok(
                    r#"{"screen_dimensions":{"width":804,"height":1748,"density":2.0}}"#,
                )),
                _ => Ok(CommandOutput::ok("")),
            }
        })
    }

    #[tokio::test]
    async fn touches_go_through_idb_in_points() {
        let runner = idb_runner();
        let (hub, root) = hub_with_idb(runner.clone(), Some("/fake/idb"));
        let id = format!("ios-simulator:{BOOTED}");
        assert_eq!(hub.input_support(&id).await.unwrap(), InputSupport::Ready);
        hub.tap(&id, ScreenPoint::new(0.5, 0.5)).await.unwrap();
        hub.press_key(&id, DeviceKey::Home).await.unwrap();
        hub.type_text(&id, "hello").await.unwrap();
        let idb: Vec<Vec<String>> = runner
            .argvs()
            .into_iter()
            .filter(|a| a[0] == "/fake/idb" && a[1] != "describe")
            .collect();
        assert_eq!(
            idb[0],
            ["/fake/idb", "ui", "tap", "--udid", BOOTED, "201", "437"]
        );
        assert_eq!(
            idb[1],
            ["/fake/idb", "ui", "button", "--udid", BOOTED, "HOME"]
        );
        assert_eq!(
            idb[2],
            ["/fake/idb", "ui", "text", "--udid", BOOTED, "--", "hello"]
        );
        assert!(hub.press_key(&id, DeviceKey::Back).await.is_err());
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn repeated_touches_reuse_the_device_and_screen_size() {
        let runner = idb_runner();
        let (hub, root) = hub_with_idb(runner.clone(), Some("/fake/idb"));
        let id = format!("ios-simulator:{BOOTED}");
        for _ in 0..3 {
            hub.tap(&id, ScreenPoint::new(0.5, 0.5)).await.unwrap();
        }
        hub.type_text(&id, "-rf").await.unwrap();
        let argvs = runner.argvs();
        let count = |word: &str| argvs.iter().filter(|a| a.iter().any(|w| w == word)).count();
        assert_eq!(count("list"), 1);
        assert_eq!(count("describe"), 1);
        assert_eq!(count("tap"), 3);
        let text = argvs
            .iter()
            .find(|a| a.contains(&"text".to_string()))
            .unwrap();
        assert_eq!(text[text.len() - 2..], ["--", "-rf"]);
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn an_apps_use_is_read_from_the_mac() {
        let list = list_json();
        let runner = MockCommandRunner::from_sync(move |program, args, _| {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match (program, args.as_slice()) {
                (_, ["simctl", "list", ..]) => Ok(CommandOutput::ok(list.clone())),
                (_, ["simctl", "spawn", _, "launchctl", "list"]) => Ok(CommandOutput::ok(
                    "321\t0\tUIKitApplication:com.example.app[0af4][rb-legacy]\n",
                )),
                ("/usr/bin/top", _) => Ok(CommandOutput::ok("%CPU MEM\n7.5  100M\n")),
                _ => Ok(CommandOutput::ok("")),
            }
        });
        let (hub, root) = hub_with_idb(runner.clone(), None);
        let id = format!("ios-simulator:{BOOTED}");
        let sample = hub.profile(&id, "com.example.app").await.unwrap();
        assert!((sample.cpu_percent - 7.5).abs() < 0.01);
        assert_eq!(sample.memory_bytes, 100 * 1024 * 1024);
        assert_eq!(sample.smooth_percent, None);
        assert!(
            runner
                .argvs()
                .iter()
                .any(|a| a.contains(&"321".to_string()))
        );
        let error = hub.profile(&id, "com.example.other").await.unwrap_err();
        assert!(error.to_string().contains("Open the app"));
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn without_idb_the_screen_is_view_only_with_a_plain_reason() {
        let (hub, root) = hub_with_idb(idb_runner(), None);
        let id = format!("ios-simulator:{BOOTED}");
        match hub.input_support(&id).await.unwrap() {
            InputSupport::ViewOnly { reason } => assert!(reason.contains("helper tool")),
            InputSupport::Ready => panic!("expected view only"),
        }
        let error = hub.tap(&id, ScreenPoint::new(0.5, 0.5)).await.unwrap_err();
        assert!(error.to_string().contains("helper tool"));
        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn lists_ios_simulators_booted_first() {
        let devices = parse_devices(&list_json()).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].id, format!("ios-simulator:{BOOTED}"));
        assert_eq!(devices[0].os_version.as_deref(), Some("iOS 18.2"));
        assert_eq!(devices[0].model.as_deref(), Some("iPhone 16 Pro"));
        assert_eq!(devices[1].state, DeviceState::Shutdown);
    }

    #[test]
    fn parses_installed_apps_user_first() {
        let apps = parse_apps(
            r#"{
            "com.apple.mobilesafari" = { ApplicationType = System; CFBundleDisplayName = Safari; };
            "com.example.shop" = { ApplicationType = User; CFBundleName = Shop;
                CFBundleShortVersionString = "2.1"; };
            "bad id" = { ApplicationType = User; };
        }"#,
        )
        .unwrap();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps[0].id, "app:ios-simulator:com.example.shop");
        assert_eq!(apps[0].name, "Shop");
        assert_eq!(apps[0].version.as_deref(), Some("2.1"));
        assert!(!apps[1].user_installed);
    }

    #[tokio::test]
    async fn screenshot_saves_into_device_media() {
        let runner = runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        let id = format!("ios-simulator:{BOOTED}");
        let outcome = hub.perform(&id, &DeviceAction::Screenshot).await.unwrap();
        let file = outcome.file.unwrap();
        assert!(file.starts_with(&root));
        assert_eq!(hub.media(Some(&id), 10).unwrap().len(), 1);
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn actions_map_to_simctl_argv() {
        let runner = runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        let id = format!("ios-simulator:{BOOTED}");
        for action in [
            DeviceAction::OpenUrl {
                url: "myapp://home".into(),
            },
            DeviceAction::SetAppearance {
                appearance: super::super::Appearance::Dark,
            },
            DeviceAction::SetPermission {
                bundle_id: "com.example.shop".into(),
                service: PermissionService::Photos,
                change: PermissionChange::Revoke,
            },
            DeviceAction::TerminateApp {
                bundle_id: "com.example.shop".into(),
            },
        ] {
            hub.perform(&id, &action).await.unwrap();
        }
        let simctl: Vec<Vec<String>> = runner
            .argvs()
            .into_iter()
            .filter(|a| a.get(2).is_some_and(|c| c != "list"))
            .collect();
        assert_eq!(
            simctl,
            vec![
                vec![XCRUN, "simctl", "openurl", BOOTED, "myapp://home"],
                vec![XCRUN, "simctl", "ui", BOOTED, "appearance", "dark"],
                vec![
                    XCRUN,
                    "simctl",
                    "privacy",
                    BOOTED,
                    "revoke",
                    "photos",
                    "com.example.shop"
                ],
                vec![XCRUN, "simctl", "terminate", BOOTED, "com.example.shop"],
            ]
            .into_iter()
            .map(|v| v.into_iter().map(String::from).collect::<Vec<_>>())
            .collect::<Vec<_>>()
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn push_writes_and_removes_payload_file() {
        let runner = runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        let id = format!("ios-simulator:{BOOTED}");
        hub.perform(
            &id,
            &DeviceAction::SendPush {
                bundle_id: "com.example.shop".into(),
                payload: json!({"aps": {"alert": "Hi"}}),
            },
        )
        .await
        .unwrap();
        let push = runner
            .argvs()
            .into_iter()
            .find(|a| a.get(2).map(String::as_str) == Some("push"))
            .unwrap();
        assert_eq!(push[4], "com.example.shop");
        assert!(!Path::new(&push[5]).exists());
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn shut_down_simulator_only_allows_boot() {
        let runner = runner();
        let (hub, root) = hub(runner.clone(), Arc::new(MockSpawner::default()));
        let id = format!("ios-simulator:{SHUTDOWN}");
        assert!(hub.perform(&id, &DeviceAction::Screenshot).await.is_err());
        hub.perform(&id, &DeviceAction::Boot).await.unwrap();
        assert!(
            runner
                .argvs()
                .iter()
                .any(|a| a == &[XCRUN, "simctl", "boot", SHUTDOWN])
        );
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn recording_starts_once_and_stops_with_sigint() {
        let runner = runner();
        let spawner = Arc::new(MockSpawner::default());
        let (hub, root) = hub(runner.clone(), spawner.clone());
        let id = format!("ios-simulator:{BOOTED}");
        hub.perform(&id, &DeviceAction::StartRecording)
            .await
            .unwrap();
        assert!(
            hub.perform(&id, &DeviceAction::StartRecording)
                .await
                .is_err()
        );
        assert!(hub.catalog().await.device(&id).unwrap().recording);
        assert_eq!(spawner.spawned.lock()[0][2], "io");
        // The mock never writes a movie, so stopping reports that nothing was saved.
        assert!(
            hub.perform(&id, &DeviceAction::StopRecording)
                .await
                .is_err()
        );
        assert!(
            runner
                .argvs()
                .iter()
                .any(|a| a == &["/bin/kill", "-INT", "4242"])
        );
        assert!(!spawner.killed.load(Ordering::SeqCst));
        assert!(!hub.catalog().await.device(&id).unwrap().recording);
        std::fs::remove_dir_all(root).ok();
    }

    #[tokio::test]
    async fn clear_container_keeps_folders_and_metadata() {
        let root = std::env::temp_dir().join(format!("sg-container-{}", uuid::Uuid::new_v4()));
        for dir in ["Documents/sub", "Library/Preferences", "tmp"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("Documents/a.txt"), b"a").unwrap();
        std::fs::write(root.join("Library/Preferences/p.plist"), b"p").unwrap();
        std::fs::write(root.join(".metadata.plist"), b"m").unwrap();
        let removed = clear_container(&root).await.unwrap();
        assert_eq!(removed, 3);
        assert!(root.join("Documents").is_dir());
        assert!(root.join(".metadata.plist").exists());
        assert!(!root.join("Library/Preferences").exists());
        std::fs::remove_dir_all(root).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clear_container_refuses_symlinked_top_folder() {
        let base = std::env::temp_dir().join(format!("sg-symlink-{}", uuid::Uuid::new_v4()));
        let root = base.join("container");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("Documents")).unwrap();
        let result = clear_container(&root).await;
        assert!(result.is_err());
        assert!(outside.join("keep.txt").exists());
        std::fs::remove_dir_all(base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clear_container_removes_inner_symlink_without_following_it() {
        let base = std::env::temp_dir().join(format!("sg-inner-{}", uuid::Uuid::new_v4()));
        let root = base.join("container");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("Documents")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("Documents/link")).unwrap();
        assert_eq!(clear_container(&root).await.unwrap(), 1);
        assert!(outside.join("keep.txt").exists());
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn container_check_refuses_other_folders() {
        let tmp = std::env::temp_dir();
        assert!(checked_container(&tmp, BOOTED).is_err());
        assert!(checked_container(Path::new("relative/path"), BOOTED).is_err());
        let fake = tmp.join(format!(
            "sg-{}/CoreSimulator/Devices/{BOOTED}/data/Containers/Data/Application/ABC",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&fake).unwrap();
        assert!(checked_container(&fake, BOOTED).is_ok());
        assert!(checked_container(&fake, SHUTDOWN).is_err());
        assert!(checked_container(fake.parent().unwrap(), BOOTED).is_err());
    }
}
