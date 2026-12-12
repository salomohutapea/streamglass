//! Typed control of attached devices. Each device family implements small traits (control,
//! logs, storage, view inspection, mirroring); [`DeviceHub`] routes ids to the family that
//! owns them and reports anything a family lacks as unsupported.

mod actions;
mod activity;
mod android;
mod family;
mod hub;
mod input;
mod inspect;
mod logs;
mod media;
mod plist;
mod process;
mod profiler;
mod simulator;
mod storage;

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::runner::PlatformError;

pub use actions::{
    ActionOutcome, Appearance, ContentSize, Coordinate, DeviceAction, EmulatorNetwork,
    MAX_PUSH_PAYLOAD_BYTES, MAX_ROUTE_POINTS, MAX_URL_LEN, PermissionChange, PermissionService,
};
pub use activity::{ActivityEntry, ActivityLog};
pub use android::{AndroidDriver, AndroidTools};
pub use family::{DeviceDriver, DeviceFamily};
pub use hub::DeviceHub;
pub use input::{DeviceInput, DeviceKey, InputCommand, InputSupport, MAX_TYPED_CHARS, ScreenPoint};
pub use inspect::{
    AccessibilityIssue, IssueKind, Rect, ScreenMirror, ViewInspector, ViewNode, ViewTree,
};
pub use logs::{
    AppProcesses, LogBatch, LogCommand, LogFormat, LogHub, LogLevel, LogLine, LogProvider, LogQuery,
};
pub use media::{DeviceMedia, MediaKind, MediaStore};
pub use process::{LineSink, ProcessSpawner, RunningProcess, TokioProcessSpawner};
pub use profiler::{AppProfiler, ProfileSample};
pub use simulator::IDB_MISSING as IDB_MISSING_MESSAGE;
pub use simulator::SimulatorDriver;
pub use storage::{
    FileBytes, FileContents, FileEntry, FilePreview, MAX_READ_BYTES, PlistFormatter,
    PlutilFormatter, PrefEntry, SqliteTable, StoragePath, StorageProvider,
};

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
    Location,
    LocationRoute,
    Accessibility,
    AirplaneMode,
    EmulatorNetwork,
    Logs,
    Storage,
    ViewTree,
    Mirror,
    Input,
    Profiler,
}

impl Capability {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Power => "Boot and shut down",
            Self::Screenshot => "Screenshots",
            Self::Recording => "Screen recording",
            Self::OpenUrl => "Open links",
            Self::Push => "Push notifications",
            Self::Appearance => "Light and dark mode",
            Self::Permissions => "App permissions",
            Self::ClearData => "Clear app data",
            Self::AppLifecycle => "Launch and stop apps",
            Self::ListApps => "Installed apps",
            Self::Location => "Simulated location",
            Self::LocationRoute => "Simulated routes",
            Self::Accessibility => "Text size and contrast",
            Self::AirplaneMode => "Airplane mode",
            Self::EmulatorNetwork => "Cellular network speed",
            Self::Logs => "Device logs",
            Self::Storage => "App storage",
            Self::ViewTree => "View hierarchy",
            Self::Mirror => "Screen mirroring",
            Self::Input => "Touch and typing",
            Self::Profiler => "App performance",
        }
    }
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
    /// Executable name, used to pick the app's lines out of the device log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_name: Option<String>,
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

pub(crate) async fn run_in_order<I, F, T>(futures: I) -> Vec<T>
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
}
