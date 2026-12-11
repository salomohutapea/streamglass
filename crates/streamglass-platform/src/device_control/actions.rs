//! Typed device actions and their validation.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Capability, DeviceKind, DeviceSummary};
use crate::runner::PlatformError;

pub const MAX_URL_LEN: usize = 2048;
pub const MAX_ROUTE_POINTS: usize = 50;
/// Apple's limit for a remote notification payload.
pub const MAX_PUSH_PAYLOAD_BYTES: usize = 4096;

static BUNDLE_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,254}$").expect("valid bundle id regex")
});
static URL_SCHEME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([A-Za-z][A-Za-z0-9+.-]{0,63}):").expect("valid scheme regex"));
const BLOCKED_SCHEMES: [&str; 4] = ["file", "javascript", "data", "vbscript"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Appearance {
    Light,
    Dark,
}

impl Appearance {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// Privacy services `simctl privacy` understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionService {
    All,
    Calendar,
    ContactsLimited,
    Contacts,
    Location,
    LocationAlways,
    PhotosAdd,
    Photos,
    MediaLibrary,
    Microphone,
    Motion,
    Reminders,
    Siri,
    Camera,
    Notifications,
}

impl PermissionService {
    pub const ALL: [Self; 15] = [
        Self::All,
        Self::Calendar,
        Self::ContactsLimited,
        Self::Contacts,
        Self::Location,
        Self::LocationAlways,
        Self::PhotosAdd,
        Self::Photos,
        Self::MediaLibrary,
        Self::Microphone,
        Self::Motion,
        Self::Reminders,
        Self::Siri,
        Self::Camera,
        Self::Notifications,
    ];

    /// Services the device family can change.
    #[must_use]
    pub fn for_kind(kind: DeviceKind) -> Vec<Self> {
        Self::ALL
            .into_iter()
            .filter(|s| s.supported_on(kind))
            .collect()
    }

    #[must_use]
    pub fn supported_on(self, kind: DeviceKind) -> bool {
        match kind {
            DeviceKind::IosSimulator => !matches!(self, Self::Camera | Self::Notifications),
            DeviceKind::AndroidEmulator | DeviceKind::AndroidDevice => {
                !self.android_permissions().is_empty()
            }
        }
    }

    /// Runtime permissions `pm grant` takes for this service.
    #[must_use]
    pub fn android_permissions(self) -> &'static [&'static str] {
        match self {
            Self::Calendar => &[
                "android.permission.READ_CALENDAR",
                "android.permission.WRITE_CALENDAR",
            ],
            Self::Contacts => &[
                "android.permission.READ_CONTACTS",
                "android.permission.WRITE_CONTACTS",
            ],
            Self::Location => &[
                "android.permission.ACCESS_FINE_LOCATION",
                "android.permission.ACCESS_COARSE_LOCATION",
            ],
            Self::LocationAlways => &[
                "android.permission.ACCESS_FINE_LOCATION",
                "android.permission.ACCESS_COARSE_LOCATION",
                "android.permission.ACCESS_BACKGROUND_LOCATION",
            ],
            Self::Photos => &[
                "android.permission.READ_MEDIA_IMAGES",
                "android.permission.READ_MEDIA_VIDEO",
            ],
            Self::Microphone => &["android.permission.RECORD_AUDIO"],
            Self::Motion => &["android.permission.ACTIVITY_RECOGNITION"],
            Self::Camera => &["android.permission.CAMERA"],
            Self::Notifications => &["android.permission.POST_NOTIFICATIONS"],
            _ => &[],
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Calendar => "calendar",
            Self::ContactsLimited => "contacts-limited",
            Self::Contacts => "contacts",
            Self::Location => "location",
            Self::LocationAlways => "location-always",
            Self::PhotosAdd => "photos-add",
            Self::Photos => "photos",
            Self::MediaLibrary => "media-library",
            Self::Microphone => "microphone",
            Self::Motion => "motion",
            Self::Reminders => "reminders",
            Self::Siri => "siri",
            Self::Camera => "camera",
            Self::Notifications => "notifications",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All permissions",
            Self::Calendar => "Calendar",
            Self::ContactsLimited => "Contacts (limited)",
            Self::Contacts => "Contacts",
            Self::Location => "Location while using",
            Self::LocationAlways => "Location always",
            Self::PhotosAdd => "Add photos",
            Self::Photos => "Photos",
            Self::MediaLibrary => "Media library",
            Self::Microphone => "Microphone",
            Self::Motion => "Motion",
            Self::Reminders => "Reminders",
            Self::Siri => "Siri",
            Self::Camera => "Camera",
            Self::Notifications => "Notifications",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionChange {
    Grant,
    Revoke,
    Reset,
}

impl PermissionChange {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grant => "grant",
            Self::Revoke => "revoke",
            Self::Reset => "reset",
        }
    }
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Grant => "Grant",
            Self::Revoke => "Revoke",
            Self::Reset => "Reset",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Coordinate {
    pub latitude: f64,
    pub longitude: f64,
}

impl Coordinate {
    pub fn validate(self) -> Result<(), PlatformError> {
        let ok = self.latitude.is_finite()
            && self.longitude.is_finite()
            && (-90.0..=90.0).contains(&self.latitude)
            && (-180.0..=180.0).contains(&self.longitude);
        if ok {
            Ok(())
        } else {
            Err(PlatformError::InvalidInput(
                "Latitude must be -90 to 90 and longitude -180 to 180".to_string(),
            ))
        }
    }

    /// `lat,lon` with fixed precision, as simctl expects.
    #[must_use]
    pub fn pair(self) -> String {
        format!("{:.6},{:.6}", self.latitude, self.longitude)
    }
}

/// Dynamic Type sizes; Android maps them onto its font scale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContentSize {
    ExtraSmall,
    Small,
    Medium,
    Large,
    ExtraLarge,
    ExtraExtraLarge,
    ExtraExtraExtraLarge,
    AccessibilityMedium,
    AccessibilityLarge,
    AccessibilityExtraLarge,
    AccessibilityExtraExtraLarge,
    AccessibilityExtraExtraExtraLarge,
}

impl ContentSize {
    pub const ALL: [Self; 12] = [
        Self::ExtraSmall,
        Self::Small,
        Self::Medium,
        Self::Large,
        Self::ExtraLarge,
        Self::ExtraExtraLarge,
        Self::ExtraExtraExtraLarge,
        Self::AccessibilityMedium,
        Self::AccessibilityLarge,
        Self::AccessibilityExtraLarge,
        Self::AccessibilityExtraExtraLarge,
        Self::AccessibilityExtraExtraExtraLarge,
    ];

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExtraSmall => "extra-small",
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::ExtraLarge => "extra-large",
            Self::ExtraExtraLarge => "extra-extra-large",
            Self::ExtraExtraExtraLarge => "extra-extra-extra-large",
            Self::AccessibilityMedium => "accessibility-medium",
            Self::AccessibilityLarge => "accessibility-large",
            Self::AccessibilityExtraLarge => "accessibility-extra-large",
            Self::AccessibilityExtraExtraLarge => "accessibility-extra-extra-large",
            Self::AccessibilityExtraExtraExtraLarge => "accessibility-extra-extra-extra-large",
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ExtraSmall => "Extra small",
            Self::Small => "Small",
            Self::Medium => "Medium",
            Self::Large => "Default",
            Self::ExtraLarge => "Large",
            Self::ExtraExtraLarge => "Extra large",
            Self::ExtraExtraExtraLarge => "Extra extra large",
            Self::AccessibilityMedium => "Accessibility M",
            Self::AccessibilityLarge => "Accessibility L",
            Self::AccessibilityExtraLarge => "Accessibility XL",
            Self::AccessibilityExtraExtraLarge => "Accessibility XXL",
            Self::AccessibilityExtraExtraExtraLarge => "Accessibility XXXL",
        }
    }

    #[must_use]
    pub fn android_font_scale(self) -> &'static str {
        match self {
            Self::ExtraSmall => "0.8",
            Self::Small => "0.85",
            Self::Medium => "0.9",
            Self::Large => "1.0",
            Self::ExtraLarge => "1.1",
            Self::ExtraExtraLarge => "1.15",
            Self::ExtraExtraExtraLarge => "1.3",
            Self::AccessibilityMedium => "1.5",
            Self::AccessibilityLarge => "1.7",
            Self::AccessibilityExtraLarge => "1.85",
            Self::AccessibilityExtraExtraLarge | Self::AccessibilityExtraExtraExtraLarge => "2.0",
        }
    }
}

/// Network speed and latency profiles the Android Emulator console accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EmulatorNetwork {
    Full,
    Lte,
    Hsdpa,
    Umts,
    Edge,
    Gprs,
}

impl EmulatorNetwork {
    pub const ALL: [Self; 6] = [
        Self::Full,
        Self::Lte,
        Self::Hsdpa,
        Self::Umts,
        Self::Edge,
        Self::Gprs,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "No limit",
            Self::Lte => "LTE",
            Self::Hsdpa => "3G (HSDPA)",
            Self::Umts => "3G (UMTS)",
            Self::Edge => "EDGE",
            Self::Gprs => "GPRS",
        }
    }

    /// `emu network speed` and `emu network delay` values.
    #[must_use]
    pub fn console_values(self) -> (&'static str, &'static str) {
        match self {
            Self::Full => ("full", "none"),
            Self::Lte => ("lte", "none"),
            Self::Hsdpa => ("hsdpa", "umts"),
            Self::Umts => ("umts", "umts"),
            Self::Edge => ("edge", "edge"),
            Self::Gprs => ("gprs", "gprs"),
        }
    }
}

/// Everything a device can be asked to do. The set is closed so every path (UI, API, MCP)
/// shares one validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum DeviceAction {
    Boot,
    Shutdown,
    Screenshot,
    StartRecording,
    StopRecording,
    OpenUrl {
        url: String,
    },
    SendPush {
        bundle_id: String,
        payload: Value,
    },
    SetAppearance {
        appearance: Appearance,
    },
    SetPermission {
        bundle_id: String,
        service: PermissionService,
        change: PermissionChange,
    },
    ClearAppData {
        bundle_id: String,
    },
    LaunchApp {
        bundle_id: String,
    },
    TerminateApp {
        bundle_id: String,
    },
    SetLocation {
        latitude: f64,
        longitude: f64,
    },
    ClearLocation,
    StartRoute {
        waypoints: Vec<Coordinate>,
        speed_kmh: f64,
    },
    SetContentSize {
        size: ContentSize,
    },
    SetHighContrast {
        enabled: bool,
    },
    SetAirplaneMode {
        enabled: bool,
    },
    SetEmulatorNetwork {
        network: EmulatorNetwork,
    },
}

impl DeviceAction {
    #[must_use]
    pub fn capability(&self) -> Capability {
        match self {
            Self::Boot | Self::Shutdown => Capability::Power,
            Self::Screenshot => Capability::Screenshot,
            Self::StartRecording | Self::StopRecording => Capability::Recording,
            Self::OpenUrl { .. } => Capability::OpenUrl,
            Self::SendPush { .. } => Capability::Push,
            Self::SetAppearance { .. } => Capability::Appearance,
            Self::SetPermission { .. } => Capability::Permissions,
            Self::ClearAppData { .. } => Capability::ClearData,
            Self::LaunchApp { .. } | Self::TerminateApp { .. } => Capability::AppLifecycle,
            Self::SetLocation { .. } | Self::ClearLocation => Capability::Location,
            Self::StartRoute { .. } => Capability::LocationRoute,
            Self::SetContentSize { .. } | Self::SetHighContrast { .. } => Capability::Accessibility,
            Self::SetAirplaneMode { .. } => Capability::AirplaneMode,
            Self::SetEmulatorNetwork { .. } => Capability::EmulatorNetwork,
        }
    }

    /// Short name for logs, approvals and toasts.
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Boot => "Boot",
            Self::Shutdown => "Shut down",
            Self::Screenshot => "Screenshot",
            Self::StartRecording => "Start recording",
            Self::StopRecording => "Stop recording",
            Self::OpenUrl { .. } => "Open link",
            Self::SendPush { .. } => "Send push notification",
            Self::SetAppearance { .. } => "Set appearance",
            Self::SetPermission { .. } => "Change permission",
            Self::ClearAppData { .. } => "Clear app data",
            Self::LaunchApp { .. } => "Launch app",
            Self::TerminateApp { .. } => "Terminate app",
            Self::SetLocation { .. } => "Set location",
            Self::ClearLocation => "Clear location",
            Self::StartRoute { .. } => "Start route",
            Self::SetContentSize { .. } => "Set text size",
            Self::SetHighContrast { .. } => "Set contrast",
            Self::SetAirplaneMode { .. } => "Set airplane mode",
            Self::SetEmulatorNetwork { .. } => "Set network speed",
        }
    }

    /// Whether the action changes the device or an app rather than only capturing it.
    #[must_use]
    pub fn changes_device(&self) -> bool {
        !matches!(
            self,
            Self::Screenshot | Self::StartRecording | Self::StopRecording
        )
    }

    /// Whether the action can lose data that cannot be restored.
    #[must_use]
    pub fn is_destructive(&self) -> bool {
        matches!(self, Self::ClearAppData { .. })
    }

    /// Whether the device has to be booted first.
    #[must_use]
    pub fn needs_booted(&self) -> bool {
        !matches!(self, Self::Boot | Self::Shutdown | Self::StopRecording)
    }

    #[must_use]
    pub fn bundle_id(&self) -> Option<&str> {
        match self {
            Self::SendPush { bundle_id, .. }
            | Self::SetPermission { bundle_id, .. }
            | Self::ClearAppData { bundle_id }
            | Self::LaunchApp { bundle_id }
            | Self::TerminateApp { bundle_id } => Some(bundle_id),
            _ => None,
        }
    }

    /// Human-readable details of what will happen, for approval prompts.
    #[must_use]
    pub fn describe(&self, device: &str) -> Vec<String> {
        let mut lines = vec![format!("Device: {device}")];
        match self {
            Self::OpenUrl { url } => lines.push(format!("Link: {url}")),
            Self::SetAppearance { appearance } => {
                lines.push(format!("Appearance: {}", appearance.as_str()));
            }
            Self::SetPermission {
                service, change, ..
            } => lines.push(format!(
                "Permission: {} {}",
                change.label(),
                service.label()
            )),
            Self::SetLocation {
                latitude,
                longitude,
            } => lines.push(format!("Location: {latitude:.5}, {longitude:.5}")),
            Self::StartRoute {
                waypoints,
                speed_kmh,
            } => lines.push(format!(
                "Route: {} points at {speed_kmh:.0} km/h",
                waypoints.len()
            )),
            Self::SetContentSize { size } => lines.push(format!("Text size: {}", size.label())),
            Self::SetHighContrast { enabled } | Self::SetAirplaneMode { enabled } => {
                lines.push(format!("On: {enabled}"));
            }
            Self::SetEmulatorNetwork { network } => {
                lines.push(format!("Network: {}", network.label()));
            }
            _ => {}
        }
        if let Some(bundle) = self.bundle_id() {
            lines.push(format!("App: {bundle}"));
        }
        lines
    }

    pub fn validate(&self) -> Result<(), PlatformError> {
        if let Some(bundle) = self.bundle_id() {
            validate_bundle_id(bundle)?;
        }
        match self {
            Self::OpenUrl { url } => validate_url(url),
            Self::SendPush { payload, .. } => validate_push_payload(payload).map(|_| ()),
            Self::SetLocation {
                latitude,
                longitude,
            } => Coordinate {
                latitude: *latitude,
                longitude: *longitude,
            }
            .validate(),
            Self::StartRoute {
                waypoints,
                speed_kmh,
            } => {
                if !(2..=MAX_ROUTE_POINTS).contains(&waypoints.len()) {
                    return Err(PlatformError::InvalidInput(format!(
                        "A route needs 2 to {MAX_ROUTE_POINTS} points"
                    )));
                }
                if !speed_kmh.is_finite() || !(1.0..=500.0).contains(speed_kmh) {
                    return Err(PlatformError::InvalidInput(
                        "Route speed must be 1 to 500 km/h".to_string(),
                    ));
                }
                waypoints.iter().try_for_each(|p| p.validate())
            }
            _ => Ok(()),
        }
    }

    /// Refuse actions the device does not support or is not ready for.
    pub fn check_against(&self, device: &DeviceSummary) -> Result<(), PlatformError> {
        if !device.supports(self.capability()) {
            return Err(PlatformError::Unsupported(format!(
                "{} is not available for {}",
                self.label(),
                device.name
            )));
        }
        if let Self::SetPermission { service, .. } = self
            && !service.supported_on(device.kind)
        {
            return Err(PlatformError::Unsupported(format!(
                "{} permission is not available for {}",
                service.label(),
                device.name
            )));
        }
        if self.needs_booted() && !device.state.is_booted() {
            return Err(PlatformError::InvalidInput(format!(
                "Boot {} first",
                device.name
            )));
        }
        Ok(())
    }
}

/// Result of a device action; `file` is set when the action produced media.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionOutcome {
    pub message: String,
    pub file: Option<PathBuf>,
}

impl ActionOutcome {
    #[must_use]
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            file: None,
        }
    }
}

pub fn validate_bundle_id(bundle_id: &str) -> Result<(), PlatformError> {
    if BUNDLE_ID_RE.is_match(bundle_id) {
        Ok(())
    } else {
        Err(PlatformError::InvalidInput(format!(
            "Invalid bundle id: {bundle_id}"
        )))
    }
}

/// Deep links and web links only: no local files or script URLs.
pub fn validate_url(url: &str) -> Result<(), PlatformError> {
    let invalid = |why: &str| Err(PlatformError::InvalidInput(format!("Invalid link: {why}")));
    if url.is_empty() || url.len() > MAX_URL_LEN {
        return invalid("it must be 1 to 2048 characters");
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return invalid("it contains spaces or control characters");
    }
    let Some(scheme) = URL_SCHEME_RE.captures(url).and_then(|c| c.get(1)) else {
        return invalid("it needs a scheme such as myapp:// or https://");
    };
    let scheme = scheme.as_str().to_ascii_lowercase();
    if BLOCKED_SCHEMES.contains(&scheme.as_str()) {
        return invalid(&format!("{scheme}: links are not allowed"));
    }
    if url.len() == scheme.len() + 1 {
        return invalid("it has nothing after the scheme");
    }
    Ok(())
}

/// Validated payload bytes for `simctl push`.
pub fn validate_push_payload(payload: &Value) -> Result<Vec<u8>, PlatformError> {
    let invalid = |why: &str| {
        Err(PlatformError::InvalidInput(format!(
            "Invalid push payload: {why}"
        )))
    };
    let Some(object) = payload.as_object() else {
        return invalid("it must be a JSON object");
    };
    if !object.get("aps").is_some_and(Value::is_object) {
        return invalid("it needs an \"aps\" object");
    }
    let bytes = serde_json::to_vec(payload)?;
    if bytes.len() > MAX_PUSH_PAYLOAD_BYTES {
        return invalid("it is larger than 4 KB");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn actions_use_tagged_camel_case_json() {
        let action: DeviceAction = serde_json::from_value(json!({
            "type": "setPermission",
            "bundleId": "com.example.app",
            "service": "location-always",
            "change": "grant"
        }))
        .unwrap();
        assert_eq!(
            action,
            DeviceAction::SetPermission {
                bundle_id: "com.example.app".into(),
                service: PermissionService::LocationAlways,
                change: PermissionChange::Grant,
            }
        );
        assert_eq!(
            serde_json::to_value(DeviceAction::Screenshot).unwrap(),
            json!({"type": "screenshot"})
        );
        assert!(
            serde_json::from_value::<DeviceAction>(json!({"type": "runShell", "cmd": "ls"}))
                .is_err()
        );
    }

    #[test]
    fn urls_allow_deep_links_and_block_local_schemes() {
        for ok in [
            "myapp://checkout?id=1",
            "https://example.com/a",
            "maps:q=coffee",
        ] {
            assert!(validate_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "no-scheme",
            "file:///etc/passwd",
            "JavaScript:alert(1)",
            "data:text/html,x",
            "myapp://a b",
            "myapp:",
            "-flag://x",
        ] {
            assert!(validate_url(bad).is_err(), "{bad}");
        }
        assert!(validate_url(&format!("https://e.com/{}", "a".repeat(MAX_URL_LEN))).is_err());
    }

    #[test]
    fn bundle_ids_reject_flags_and_paths() {
        assert!(validate_bundle_id("com.example.App-Dev").is_ok());
        for bad in ["", "-h", "com/example", "com.example app", "../x"] {
            assert!(validate_bundle_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn push_payload_needs_aps_and_size_limit() {
        assert!(validate_push_payload(&json!({"aps": {"alert": "Hi"}})).is_ok());
        assert!(validate_push_payload(&json!({"alert": "Hi"})).is_err());
        assert!(validate_push_payload(&json!([1])).is_err());
        let big = "x".repeat(MAX_PUSH_PAYLOAD_BYTES);
        assert!(validate_push_payload(&json!({"aps": {"alert": big}})).is_err());
    }

    #[test]
    fn location_and_route_validation() {
        assert!(
            DeviceAction::SetLocation {
                latitude: -6.2,
                longitude: 106.8
            }
            .validate()
            .is_ok()
        );
        assert!(
            DeviceAction::SetLocation {
                latitude: 91.0,
                longitude: 0.0
            }
            .validate()
            .is_err()
        );
        let point = Coordinate {
            latitude: 1.0,
            longitude: 2.0,
        };
        assert_eq!(point.pair(), "1.000000,2.000000");
        let route = |n: usize, speed: f64| DeviceAction::StartRoute {
            waypoints: vec![point; n],
            speed_kmh: speed,
        };
        assert!(route(2, 50.0).validate().is_ok());
        assert!(route(1, 50.0).validate().is_err());
        assert!(route(2, f64::NAN).validate().is_err());
        assert!(route(MAX_ROUTE_POINTS + 1, 50.0).validate().is_err());
    }

    #[test]
    fn permissions_follow_the_platform() {
        assert!(!PermissionService::Camera.supported_on(DeviceKind::IosSimulator));
        assert!(PermissionService::Camera.supported_on(DeviceKind::AndroidDevice));
        assert!(!PermissionService::Siri.supported_on(DeviceKind::AndroidEmulator));
        assert_eq!(
            PermissionService::for_kind(DeviceKind::IosSimulator).len(),
            13
        );
    }

    #[test]
    fn check_against_requires_capability_and_boot() {
        let mut device = DeviceSummary {
            id: "ios-simulator:A".into(),
            kind: super::super::DeviceKind::IosSimulator,
            name: "iPhone 16".into(),
            os_version: None,
            model: None,
            state: super::super::DeviceState::Shutdown,
            capabilities: vec![Capability::Power, Capability::Screenshot],
            recording: false,
        };
        assert!(DeviceAction::Boot.check_against(&device).is_ok());
        assert!(DeviceAction::Screenshot.check_against(&device).is_err());
        device.state = super::super::DeviceState::Booted;
        assert!(DeviceAction::Screenshot.check_against(&device).is_ok());
        let push = DeviceAction::SendPush {
            bundle_id: "com.example".into(),
            payload: json!({"aps": {}}),
        };
        assert!(matches!(
            push.check_against(&device),
            Err(PlatformError::Unsupported(_))
        ));
    }
}
