//! Typed control of attached devices behind one driver interface: iOS simulators today,
//! Android emulators and devices plug in as further [`DeviceDriver`]s.

mod actions;
mod media;
mod plist;
mod process;
mod simulator;

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::runner::{BoxFuture, CommandRunner, PlatformError};

pub use actions::{
    ActionOutcome, Appearance, DeviceAction, MAX_PUSH_PAYLOAD_BYTES, MAX_URL_LEN, PermissionChange,
    PermissionService,
};
pub use media::{DeviceMedia, MediaKind, MediaStore};
pub use process::{ProcessSpawner, RunningProcess, TokioProcessSpawner};
pub use simulator::SimulatorDriver;

static DEVICE_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[a-z][a-z-]{0,39}:[A-Za-z0-9._:\[\]-]{1,200}$").expect("valid device id regex")
});

/// Kind of device; ids use the same prefixes as traffic attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceKind {
    IosSimulator,
    AndroidEmulator,
    AndroidDevice,
}

impl DeviceKind {
    pub const ALL: [Self; 3] = [
        Self::IosSimulator,
        Self::AndroidEmulator,
        Self::AndroidDevice,
    ];

    /// Attribution id prefix, e.g. `ios-simulator`.
    #[must_use]
    pub fn id_prefix(self) -> &'static str {
        match self {
            Self::IosSimulator => "ios-simulator",
            Self::AndroidEmulator => "android-emulator",
            Self::AndroidDevice => "android-device",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::IosSimulator => "iOS Simulators",
            Self::AndroidEmulator => "Android Emulators",
            Self::AndroidDevice => "Android Devices",
        }
    }

    /// Kind and native id (UDID, AVD name or serial) of an attribution id.
    #[must_use]
    pub fn split_id(id: &str) -> Option<(Self, &str)> {
        let (prefix, native) = id.split_once(':')?;
        let kind = Self::ALL.into_iter().find(|k| k.id_prefix() == prefix)?;
        (!native.is_empty()).then_some((kind, native))
    }

    #[must_use]
    pub fn device_id(self, native: &str) -> String {
        format!("{}:{native}", self.id_prefix())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceState {
    Booted,
    Booting,
    Shutdown,
    ShuttingDown,
    Unknown,
}

impl DeviceState {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Booted => "Booted",
            Self::Booting => "Booting",
            Self::Shutdown => "Shut down",
            Self::ShuttingDown => "Shutting down",
            Self::Unknown => "Unknown",
        }
    }

    #[must_use]
    pub fn is_booted(self) -> bool {
        self == Self::Booted
    }
}

/// What a driver can do with a device; actions map onto exactly one capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Capability {
    Power,
    Screenshot,
    Recording,
    OpenUrl,
    Push,
    Appearance,
    Permissions,
    ClearData,
    AppLifecycle,
    ListApps,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub id: String,
    pub kind: DeviceKind,
    pub name: String,
    pub os_version: Option<String>,
    pub model: Option<String>,
    pub state: DeviceState,
    pub capabilities: Vec<Capability>,
    pub recording: bool,
}

impl DeviceSummary {
    #[must_use]
    pub fn supports(&self, capability: Capability) -> bool {
        self.capabilities.contains(&capability)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceApp {
    /// Traffic attribution id, e.g. `app:ios-simulator:com.example.app`.
    pub id: String,
    pub bundle_id: String,
    pub name: String,
    pub version: Option<String>,
    pub user_installed: bool,
}

/// Whether one driver's devices could be listed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSource {
    pub kind: DeviceKind,
    pub available: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCatalog {
    pub devices: Vec<DeviceSummary>,
    pub sources: Vec<DeviceSource>,
}

impl DeviceCatalog {
    #[must_use]
    pub fn device(&self, id: &str) -> Option<&DeviceSummary> {
        self.devices.iter().find(|d| d.id == id)
    }
}

/// One family of devices. Every operation takes validated, typed input; drivers never run
/// caller-supplied commands.
pub trait DeviceDriver: Send + Sync {
    fn kind(&self) -> DeviceKind;

    fn list(&self) -> BoxFuture<'_, Result<Vec<DeviceSummary>, PlatformError>>;

    fn apps<'a>(
        &'a self,
        native_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<DeviceApp>, PlatformError>>;

    fn perform<'a>(
        &'a self,
        native_id: &'a str,
        action: &'a DeviceAction,
        media: &'a MediaStore,
    ) -> BoxFuture<'a, Result<ActionOutcome, PlatformError>>;

    /// Stop long-running work such as recordings before the app quits.
    fn shutdown(&self) -> BoxFuture<'_, ()>;
}

/// Routes device operations to the driver that owns each id.
pub struct DeviceHub {
    drivers: Vec<Arc<dyn DeviceDriver>>,
    media: MediaStore,
}

impl std::fmt::Debug for DeviceHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceHub")
            .field(
                "drivers",
                &self.drivers.iter().map(|d| d.kind()).collect::<Vec<_>>(),
            )
            .field("media", &self.media)
            .finish()
    }
}

impl DeviceHub {
    #[must_use]
    pub fn new(media_dir: PathBuf) -> Self {
        Self {
            drivers: Vec::new(),
            media: MediaStore::new(media_dir),
        }
    }

    /// Hub with the drivers this host supports; media lives under `<data_dir>/device-media`.
    #[must_use]
    pub fn for_host(data_dir: &Path, runner: Arc<dyn CommandRunner>) -> Self {
        let hub = Self::new(data_dir.join("device-media"));
        if cfg!(target_os = "macos") {
            hub.with_driver(Arc::new(SimulatorDriver::new(
                runner,
                Arc::new(TokioProcessSpawner),
            )))
        } else {
            hub
        }
    }

    #[must_use]
    pub fn with_driver(mut self, driver: Arc<dyn DeviceDriver>) -> Self {
        self.drivers.retain(|d| d.kind() != driver.kind());
        self.drivers.push(driver);
        self
    }

    #[must_use]
    pub fn media_store(&self) -> &MediaStore {
        &self.media
    }

    pub async fn catalog(&self) -> DeviceCatalog {
        let results = run_in_order(
            self.drivers
                .iter()
                .map(|d| async move { (d.kind(), d.list().await) }),
        )
        .await;
        let mut catalog = DeviceCatalog::default();
        for (kind, result) in results {
            match result {
                Ok(devices) => {
                    catalog.devices.extend(devices);
                    catalog.sources.push(DeviceSource {
                        kind,
                        available: true,
                        error: None,
                    });
                }
                Err(error) => catalog.sources.push(DeviceSource {
                    kind,
                    available: false,
                    error: Some(error.to_string()),
                }),
            }
        }
        catalog
    }

    pub async fn apps(&self, device_id: &str) -> Result<Vec<DeviceApp>, PlatformError> {
        let (driver, native) = self.route(device_id)?;
        driver.apps(native).await
    }

    pub async fn perform(
        &self,
        device_id: &str,
        action: &DeviceAction,
    ) -> Result<ActionOutcome, PlatformError> {
        action.validate()?;
        let (driver, native) = self.route(device_id)?;
        driver.perform(native, action, &self.media).await
    }

    /// Screenshots and recordings, newest first, optionally for one device.
    pub fn media(
        &self,
        device_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DeviceMedia>, PlatformError> {
        if let Some(id) = device_id {
            validate_device_id(id)?;
        }
        self.media.list(device_id, limit)
    }

    pub async fn shutdown(&self) {
        run_in_order(self.drivers.iter().map(|d| d.shutdown())).await;
    }

    fn route<'a>(
        &self,
        device_id: &'a str,
    ) -> Result<(&Arc<dyn DeviceDriver>, &'a str), PlatformError> {
        validate_device_id(device_id)?;
        let (kind, native) = DeviceKind::split_id(device_id)
            .ok_or_else(|| PlatformError::InvalidInput(format!("Unknown device: {device_id}")))?;
        let driver = self
            .drivers
            .iter()
            .find(|d| d.kind() == kind)
            .ok_or_else(|| {
                PlatformError::Unsupported(format!("{} are not available here", kind.label()))
            })?;
        Ok((driver, native))
    }
}

/// Reject ids that are not `<kind>:<native id>` in the attribution format.
pub fn validate_device_id(id: &str) -> Result<(), PlatformError> {
    if DEVICE_ID_RE.is_match(id) {
        Ok(())
    } else {
        Err(PlatformError::InvalidInput(format!(
            "Invalid device id: {id}"
        )))
    }
}

/// Short text for showing a device error to a person; drops simctl's generic preamble.
pub fn error_message(err: &PlatformError) -> String {
    match err {
        PlatformError::InvalidInput(message) | PlatformError::Unsupported(message) => {
            message.clone()
        }
        PlatformError::CommandFailed {
            program,
            stdout,
            stderr,
            ..
        } => stderr
            .lines()
            .chain(stdout.lines())
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("An error was encountered"))
            .map_or_else(|| format!("{program} failed"), str::to_owned),
        PlatformError::Timeout(_) => "The device took too long to respond".to_string(),
        other => other.to_string(),
    }
}

async fn run_in_order<I, F, T>(futures: I) -> Vec<T>
where
    I: IntoIterator<Item = F>,
    F: std::future::Future<Output = T>,
{
    let mut out = Vec::new();
    let pinned: Vec<_> = futures.into_iter().map(Box::pin).collect();
    for fut in pinned {
        out.push(fut.await);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_message_skips_simctl_preamble() {
        let err = PlatformError::CommandFailed {
            program: "/usr/bin/xcrun".into(),
            status_code: Some(149),
            stdout: String::new(),
            stderr: "An error was encountered processing the command (code=405):\nUnable to lookup in current state: Shutdown\n".into(),
        };
        assert_eq!(
            error_message(&err),
            "Unable to lookup in current state: Shutdown"
        );
        let unsupported =
            PlatformError::Unsupported("Android Emulators are not available here".into());
        assert_eq!(
            error_message(&unsupported),
            "Android Emulators are not available here"
        );
    }

    #[test]
    fn device_ids_round_trip_through_kinds() {
        let id = DeviceKind::IosSimulator.device_id("ABC-123");
        assert_eq!(id, "ios-simulator:ABC-123");
        assert_eq!(
            DeviceKind::split_id(&id),
            Some((DeviceKind::IosSimulator, "ABC-123"))
        );
        assert_eq!(DeviceKind::split_id("mac:local"), None);
        assert_eq!(DeviceKind::split_id("ios-simulator:"), None);
    }

    #[test]
    fn device_id_validation_rejects_shell_and_paths() {
        assert!(validate_device_id("ios-simulator:6F9A1C2D-0000-4E8B-9A11-1234567890AB").is_ok());
        assert!(validate_device_id("android-device:192.168.1.20:5555").is_ok());
        for bad in [
            "",
            "ios-simulator",
            "ios-simulator:a b",
            "ios-simulator:$(rm)",
            "ios-simulator:../x/y",
            "IOS:abc",
        ] {
            assert!(validate_device_id(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn hub_reports_missing_driver_as_unsupported() {
        let hub = DeviceHub::new(std::env::temp_dir().join("sg-hub-none"));
        let err = hub
            .perform("ios-simulator:ABC", &DeviceAction::Screenshot)
            .await
            .unwrap_err();
        assert!(matches!(err, PlatformError::Unsupported(_)));
        assert!(hub.catalog().await.devices.is_empty());
    }
}
