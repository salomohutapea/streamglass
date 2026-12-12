//! Device-first app shell model: sections, device kinds and the opt-in preference.
//!
//! The shell wraps today's workbench in a device and app switcher plus a section rail. It is off
//! by default; [`DeviceShellPrefs::enabled`] turns it on and [`DEVICE_SHELL_ENV`] overrides that
//! for development builds. Everything here is plain data so it stays unit-testable.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::state::is_loopback_device_id;
use crate::theme::Platform;

/// Environment override: `1` forces the shell on, `0` forces it off, anything else defers to
/// the saved preference.
pub const DEVICE_SHELL_ENV: &str = "STREAMGLASS_DEVICE_SHELL";
/// Longest device or application id kept in preferences.
pub const CONTEXT_ID_MAX: usize = 512;

/// One entry of the section rail, in rail order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ShellSection {
    Overview,
    Activity,
    #[default]
    Network,
    Logs,
    Storage,
    Simulate,
    Inspect,
    Profiler,
    Screen,
}

impl ShellSection {
    /// Rail order; `⌃1`..`⌃9` follow it.
    pub const ALL: [Self; 9] = [
        Self::Overview,
        Self::Activity,
        Self::Network,
        Self::Logs,
        Self::Storage,
        Self::Simulate,
        Self::Inspect,
        Self::Profiler,
        Self::Screen,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Activity => "Activity",
            Self::Network => "Network",
            Self::Logs => "Logs",
            Self::Storage => "Storage",
            Self::Simulate => "Simulate",
            Self::Inspect => "Inspect",
            Self::Profiler => "Profiler",
            Self::Screen => "Screen",
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Activity => "activity",
            Self::Network => "network",
            Self::Logs => "logs",
            Self::Storage => "storage",
            Self::Simulate => "simulate",
            Self::Inspect => "inspect",
            Self::Profiler => "profiler",
            Self::Screen => "screen",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == value)
    }

    /// Shortcut glyphs shown in tooltips and the shortcut sheet.
    #[must_use]
    pub fn shortcut(self) -> &'static str {
        match self {
            Self::Overview => "⌃1",
            Self::Activity => "⌃2",
            Self::Network => "⌃3",
            Self::Logs => "⌃4",
            Self::Storage => "⌃5",
            Self::Simulate => "⌃6",
            Self::Inspect => "⌃7",
            Self::Profiler => "⌃8",
            Self::Screen => "⌃9",
        }
    }

    /// One line on what the section shows, used by the rail tooltip and empty states.
    #[must_use]
    pub fn summary(self) -> &'static str {
        match self {
            Self::Overview => "The device, the app and quick actions at a glance.",
            Self::Activity => "Everything that happened on this device, newest first.",
            Self::Network => "Requests the app made, with tools to pause and change them.",
            Self::Logs => "Messages the app writes while it runs.",
            Self::Storage => "Files and saved settings inside the app.",
            Self::Simulate => "Change location, network speed, text size and contrast.",
            Self::Inspect => "What is on screen, with an accessibility check.",
            Self::Profiler => "See how much power and memory an app is using.",
            Self::Screen => "Watch the device live and tap, swipe and type on it.",
        }
    }
}

/// What kind of device the current context points at, derived from its attribution id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceKind {
    /// No device picked: every device's traffic.
    AllDevices,
    Mac,
    IosSimulator,
    AndroidEmulator,
    AndroidDevice,
    /// Any other client that reaches the proxy by address (a phone on the LAN, another machine).
    NetworkClient,
}

impl From<streamglass_platform::device_control::DeviceKind> for DeviceKind {
    fn from(kind: streamglass_platform::device_control::DeviceKind) -> Self {
        use streamglass_platform::device_control::DeviceKind as Platform;
        match kind {
            Platform::IosSimulator => Self::IosSimulator,
            Platform::AndroidEmulator => Self::AndroidEmulator,
            Platform::AndroidDevice => Self::AndroidDevice,
        }
    }
}

impl DeviceKind {
    #[must_use]
    pub fn of(device: Option<&str>) -> Self {
        let Some(id) = device.map(str::trim).filter(|id| !id.is_empty()) else {
            return Self::AllDevices;
        };
        if id.starts_with("ios-simulator:") {
            Self::IosSimulator
        } else if id.starts_with("android-emulator:") {
            Self::AndroidEmulator
        } else if id.starts_with("android-device:") {
            Self::AndroidDevice
        } else if is_loopback_device_id(id) {
            Self::Mac
        } else {
            Self::NetworkClient
        }
    }

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::AllDevices => "All devices",
            Self::Mac => "This Mac",
            Self::IosSimulator => "iOS Simulator",
            Self::AndroidEmulator => "Android emulator",
            Self::AndroidDevice => "Android device",
            Self::NetworkClient => "Network client",
        }
    }

    /// Which platform accent colors the chrome for this kind.
    #[must_use]
    pub fn platform(self) -> Platform {
        match self {
            Self::IosSimulator => Platform::Apple,
            Self::AndroidEmulator | Self::AndroidDevice => Platform::Android,
            _ => Platform::Neutral,
        }
    }

    /// Sections the rail offers for this kind, in rail order. Driver capabilities will refine
    /// this once device drivers report them.
    #[must_use]
    pub fn sections(self) -> &'static [ShellSection] {
        use ShellSection::*;
        match self {
            Self::AllDevices => &[Overview, Activity, Network],
            Self::Mac | Self::NetworkClient => &[Overview, Network],
            Self::IosSimulator | Self::AndroidEmulator | Self::AndroidDevice => &ShellSection::ALL,
        }
    }

    #[must_use]
    pub fn supports(self, section: ShellSection) -> bool {
        self.sections().contains(&section)
    }

    /// `wanted` when this kind offers it, otherwise Network, which every kind offers.
    #[must_use]
    pub fn resolve(self, wanted: ShellSection) -> ShellSection {
        if self.supports(wanted) {
            wanted
        } else {
            ShellSection::Network
        }
    }
}

/// Persisted shell state (`streamglass.deviceShell.v1`). Omitted from the preferences file while
/// it holds only defaults.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceShellPrefs {
    /// Feature toggle for the device-first layout.
    pub enabled: bool,
    /// Last section picked in the rail.
    pub section: ShellSection,
    /// Last device picked in the switcher; `None` means all devices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Last application picked in the switcher.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

impl DeviceShellPrefs {
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Lenient decode: each field independently falls back to its default.
    #[must_use]
    pub fn from_json_value(value: &Value) -> Self {
        let mut prefs = Self::default();
        let Some(object) = value.as_object() else {
            return prefs;
        };
        if let Some(enabled) = object.get("enabled").and_then(Value::as_bool) {
            prefs.enabled = enabled;
        }
        if let Some(section) = object
            .get("section")
            .and_then(Value::as_str)
            .and_then(ShellSection::parse)
        {
            prefs.section = section;
        }
        prefs.device = object
            .get("device")
            .and_then(Value::as_str)
            .map(str::to_string);
        prefs.app = object
            .get("app")
            .and_then(Value::as_str)
            .map(str::to_string);
        prefs.sanitize();
        prefs
    }

    pub fn sanitize(&mut self) {
        for id in [&mut self.device, &mut self.app] {
            if id
                .as_deref()
                .is_some_and(|v| v.trim().is_empty() || v.chars().count() > CONTEXT_ID_MAX)
            {
                *id = None;
            }
        }
    }
}

impl<'de> Deserialize<'de> for DeviceShellPrefs {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Value::deserialize(deserializer).map(|value| Self::from_json_value(&value))
    }
}

/// Parse [`DEVICE_SHELL_ENV`].
#[must_use]
pub fn env_override(raw: Option<&str>) -> Option<bool> {
    match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "on" | "yes") => Some(true),
        Some("0" | "false" | "off" | "no") => Some(false),
        _ => None,
    }
}

/// Read [`DEVICE_SHELL_ENV`] from the process environment.
#[must_use]
pub fn env_override_from_process() -> Option<bool> {
    env_override(std::env::var(DEVICE_SHELL_ENV).ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sections_round_trip_and_keep_rail_order() {
        for section in ShellSection::ALL {
            assert_eq!(ShellSection::parse(section.as_str()), Some(section));
        }
        assert_eq!(ShellSection::parse("network-ish"), None);
        let shortcuts: Vec<_> = ShellSection::ALL.iter().map(|s| s.shortcut()).collect();
        assert_eq!(
            shortcuts,
            ["⌃1", "⌃2", "⌃3", "⌃4", "⌃5", "⌃6", "⌃7", "⌃8", "⌃9"]
        );
        assert_eq!(ShellSection::default(), ShellSection::Network);
    }

    #[test]
    fn device_kind_follows_attribution_ids() {
        assert_eq!(DeviceKind::of(None), DeviceKind::AllDevices);
        assert_eq!(DeviceKind::of(Some("  ")), DeviceKind::AllDevices);
        assert_eq!(
            DeviceKind::of(Some("ios-simulator:ABC")),
            DeviceKind::IosSimulator
        );
        assert_eq!(
            DeviceKind::of(Some("android-emulator:Pixel_9")),
            DeviceKind::AndroidEmulator
        );
        assert_eq!(
            DeviceKind::of(Some("android-device:R5CT")),
            DeviceKind::AndroidDevice
        );
        assert_eq!(DeviceKind::of(Some("127.0.0.1")), DeviceKind::Mac);
        assert_eq!(DeviceKind::of(Some("::1")), DeviceKind::Mac);
        assert_eq!(
            DeviceKind::of(Some("192.168.1.5")),
            DeviceKind::NetworkClient
        );
    }

    #[test]
    fn every_kind_offers_network_and_resolves_missing_sections_to_it() {
        for kind in [
            DeviceKind::AllDevices,
            DeviceKind::Mac,
            DeviceKind::IosSimulator,
            DeviceKind::AndroidEmulator,
            DeviceKind::AndroidDevice,
            DeviceKind::NetworkClient,
        ] {
            assert!(kind.supports(ShellSection::Network));
            assert!(kind.supports(ShellSection::Overview));
            let order: Vec<_> = ShellSection::ALL
                .into_iter()
                .filter(|s| kind.supports(*s))
                .collect();
            assert_eq!(order, kind.sections(), "{kind:?} keeps rail order");
        }
        assert_eq!(
            DeviceKind::Mac.resolve(ShellSection::Logs),
            ShellSection::Network
        );
        assert_eq!(
            DeviceKind::IosSimulator.resolve(ShellSection::Logs),
            ShellSection::Logs
        );
    }

    #[test]
    fn prefs_default_off_and_decode_leniently() {
        let prefs = DeviceShellPrefs::default();
        assert!(!prefs.enabled);
        assert!(prefs.is_default());

        let decoded = DeviceShellPrefs::from_json_value(&json!({
            "enabled": true,
            "section": "logs",
            "device": "ios-simulator:ABC",
            "app": "com.example.trip"
        }));
        assert!(decoded.enabled);
        assert_eq!(decoded.section, ShellSection::Logs);
        assert_eq!(decoded.device.as_deref(), Some("ios-simulator:ABC"));
        assert_eq!(decoded.app.as_deref(), Some("com.example.trip"));

        let round_trip: DeviceShellPrefs =
            serde_json::from_value(serde_json::to_value(&decoded).unwrap()).unwrap();
        assert_eq!(round_trip, decoded);

        let hostile = DeviceShellPrefs::from_json_value(&json!({
            "enabled": "yes",
            "section": 4,
            "device": "",
            "app": "x".repeat(CONTEXT_ID_MAX + 1)
        }));
        assert_eq!(hostile, DeviceShellPrefs::default());
        assert_eq!(
            DeviceShellPrefs::from_json_value(&json!("on")),
            DeviceShellPrefs::default()
        );
    }

    #[test]
    fn env_override_accepts_common_spellings_only() {
        assert_eq!(env_override(Some("1")), Some(true));
        assert_eq!(env_override(Some(" On ")), Some(true));
        assert_eq!(env_override(Some("0")), Some(false));
        assert_eq!(env_override(Some("false")), Some(false));
        assert_eq!(env_override(Some("maybe")), None);
        assert_eq!(env_override(None), None);
    }
}
