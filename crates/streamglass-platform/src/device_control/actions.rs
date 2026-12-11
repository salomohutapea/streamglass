//! Typed device actions and their validation.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Capability, DeviceSummary};
use crate::runner::PlatformError;

pub const MAX_URL_LEN: usize = 2048;
/// Apple's limit for a remote notification payload.
pub const MAX_PUSH_PAYLOAD_BYTES: usize = 4096;

static BUNDLE_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9][A-Za-z0-9.-]{0,254}$").expect("valid bundle id regex")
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
}

impl PermissionService {
    pub const ALL: [Self; 13] = [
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
    ];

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
