//! Persisted local UI preferences (`<data_dir>/ui-preferences.json`).
//!
//! Replaces the renderer's 18 `localStorage` keys (spec §L) plus the Electron main process's
//! `ui-zoom.json`. The JSON object uses the original key names so the files are easy to diff
//! against the Electron app, but values are typed (`true` instead of `'1'`).
//!
//! Loading is lenient like the renderer's `try/catch` reads: an invalid or missing key falls
//! back to its default without discarding the rest. Saving is atomic (temp file + rename).

use std::collections::{BTreeMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::shell::DeviceShellPrefs;
use crate::theme::{ThemeMode, WindowKind, metrics};

/// Preferences JSON file name inside `<data_dir>`.
pub const PREFERENCES_FILE: &str = "ui-preferences.json";
/// Electron zoom file name inside `<data_dir>`.
pub const ELECTRON_ZOOM_FILE: &str = "ui-zoom.json";

// localStorage keys (spec §L), kept verbatim.
/// Theme mode key.
pub const KEY_THEME: &str = "theme";
/// Sidebar pinned key.
pub const KEY_SIDEBAR_PINNED: &str = "streamglass.sidebar.pinned";
/// Sidebar width key.
pub const KEY_SIDEBAR_WIDTH: &str = "streamglass.sidebar.width";
/// Sidebar collapsed-sections key.
pub const KEY_SIDEBAR_SECTIONS: &str = "streamglass.sidebarSections.v1";
/// Sidebar favorites key.
pub const KEY_FAVORITES: &str = "streamglass.sidebar.favorites";
/// Hidden domains key.
pub const KEY_HIDDEN_DOMAINS: &str = "streamglass.domains.hidden";
/// Inspector position key.
pub const KEY_INSPECTOR_POSITION: &str = "streamglass.inspector.position";
/// Inspector width key.
pub const KEY_INSPECTOR_WIDTH: &str = "streamglass.inspector.width";
/// Inspector height key.
pub const KEY_INSPECTOR_HEIGHT: &str = "streamglass.inspector.height";
/// Inspector hidden key.
pub const KEY_INSPECTOR_HIDDEN: &str = "streamglass.inspector.hidden";
/// Visible columns key.
pub const KEY_COLUMNS: &str = "streamglass.columns.v1";
/// Column widths key.
pub const KEY_COLUMN_WIDTHS: &str = "streamglass.columnWidths.v1";
/// First-run SSL column flag key.
pub const KEY_SSL_COLUMN: &str = "streamglass.sslColumn.v1";
/// First-run Fields column flag key.
pub const KEY_FIELDS_COLUMN: &str = "streamglass.fieldsColumn.v1";
/// Device labels key.
pub const KEY_DEVICE_LABELS: &str = "streamglass.deviceLabels";
/// Command palette recent commands key.
pub const KEY_PALETTE_RECENT: &str = "streamglass.palette.recent.v1";
/// Onboarding completion key.
pub const KEY_ONBOARDING: &str = "streamglass.onboarding.v1";
/// Dismissed update version key.
pub const KEY_UPDATE_DISMISSED: &str = "streamglass.update.dismissed";
/// Not a localStorage key: Electron kept it in `ui-zoom.json` (`{level}`), shared by all windows.
pub const KEY_UI_ZOOM: &str = "uiZoom";
/// First-run ID column flag key (Rust app only; not an Electron `localStorage` key).
pub const KEY_ID_COLUMN: &str = "streamglass.idColumn.v1";
/// macOS Liquid Glass chrome toggle key (Rust app only).
pub const KEY_GLASS_CHROME: &str = "streamglass.appearance.glassChrome.v1";
/// Per-window-kind saved screen geometry key (Rust app only).
pub const KEY_WINDOW_BOUNDS: &str = "streamglass.windowBounds.v1";
/// Device-first shell toggle and last context key (Rust app only).
pub const KEY_DEVICE_SHELL: &str = "streamglass.deviceShell.v1";

/// The 18 renderer `localStorage` keys, in spec §L order.
pub const LOCAL_STORAGE_KEYS: [&str; 18] = [
    KEY_THEME,
    KEY_SIDEBAR_PINNED,
    KEY_SIDEBAR_WIDTH,
    KEY_SIDEBAR_SECTIONS,
    KEY_FAVORITES,
    KEY_HIDDEN_DOMAINS,
    KEY_INSPECTOR_POSITION,
    KEY_INSPECTOR_WIDTH,
    KEY_INSPECTOR_HEIGHT,
    KEY_INSPECTOR_HIDDEN,
    KEY_COLUMNS,
    KEY_COLUMN_WIDTHS,
    KEY_SSL_COLUMN,
    KEY_FIELDS_COLUMN,
    KEY_DEVICE_LABELS,
    KEY_PALETTE_RECENT,
    KEY_ONBOARDING,
    KEY_UPDATE_DISMISSED,
];

/// Maximum favorites stored per category.
pub const FAVORITES_LIMIT: usize = 50;
/// Maximum hidden domain hosts persisted.
pub const HIDDEN_DOMAINS_LIMIT: usize = 500;
/// Maximum recent command palette entries persisted.
pub const PALETTE_RECENT_LIMIT: usize = 6;
/// Maximum characters in a custom device label name.
pub const DEVICE_LABEL_NAME_MAX: usize = 80;
/// Maximum persisted window-bounds entries accepted from disk.
pub const MAX_WINDOW_BOUNDS: usize = 16;

/// Electron `ZOOM_LEVELS = {min:-2, max:2, step:0.5}` (Chromium zoom levels; factor = 1.2^level).
pub const UI_ZOOM_MIN: f32 = -2.0;
/// Maximum Chromium zoom level.
pub const UI_ZOOM_MAX: f32 = 2.0;
/// Step size per zoom increment/decrement.
pub const UI_ZOOM_STEP: f32 = 0.5;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Column ids
// ---------------------------------------------------------------------------

/// Traffic table column ids (`traffic-preferences.mjs:1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ColumnId {
    Id,
    Method,
    Request,
    Time,
    Status,
    Duration,
    ServerTime,
    Protocol,
    Device,
    Application,
    Host,
    Path,
    Events,
    Fields,
    Ssl,
}

impl ColumnId {
    /// `columnIds` in source order.
    pub const ALL: [ColumnId; 15] = [
        Self::Id,
        Self::Method,
        Self::Request,
        Self::Time,
        Self::Status,
        Self::Duration,
        Self::ServerTime,
        Self::Protocol,
        Self::Device,
        Self::Application,
        Self::Host,
        Self::Path,
        Self::Events,
        Self::Fields,
        Self::Ssl,
    ];

    /// Working-tree `defaultColumns` (§M.1: the new set, not method/request/status/duration).
    pub const DEFAULT_VISIBLE: [ColumnId; 6] = [
        Self::Method,
        Self::Request,
        Self::Time,
        Self::Ssl,
        Self::Device,
        Self::Fields,
    ];

    /// Return the serialized camelCase column identifier.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Id => "id",
            Self::Method => "method",
            Self::Request => "request",
            Self::Time => "time",
            Self::Status => "status",
            Self::Duration => "duration",
            Self::ServerTime => "serverTime",
            Self::Protocol => "protocol",
            Self::Device => "device",
            Self::Application => "application",
            Self::Host => "host",
            Self::Path => "path",
            Self::Events => "events",
            Self::Fields => "fields",
            Self::Ssl => "ssl",
        }
    }

    /// Parse a column id string, returning `None` if unknown.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|id| id.as_str() == value)
    }

    /// Return the human-readable column header label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Id => "#",
            Self::Method => "Method",
            Self::Request => "Request",
            Self::Time => "Time",
            Self::Status => "Status",
            Self::Duration => "Duration",
            Self::ServerTime => "Server time",
            Self::Protocol => "Protocol",
            Self::Device => "Device",
            Self::Application => "Application",
            Self::Host => "Host",
            Self::Path => "Path",
            Self::Events => "Events",
            Self::Fields => "Custom Fields",
            Self::Ssl => "SSL",
        }
    }

    /// Default width in px; `None` for the flexible request column (`max(320, remaining)`).
    #[must_use]
    pub fn default_width(self) -> Option<u32> {
        match self {
            Self::Id => Some(60),
            Self::Method => Some(104),
            Self::Request => None,
            Self::Time | Self::ServerTime => Some(100),
            Self::Status | Self::Duration | Self::Protocol | Self::Events => Some(85),
            Self::Device | Self::Application => Some(120),
            Self::Host => Some(200),
            Self::Path => Some(240),
            Self::Fields => Some(320),
            Self::Ssl => Some(52),
        }
    }
}

impl FromStr for ColumnId {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value).ok_or_else(|| format!("unknown column id: {value}"))
    }
}

/// `readColumns`: keep known ids once each, in order; empty falls back to defaults.
#[must_use]
pub fn sanitize_columns(columns: &[ColumnId]) -> Vec<ColumnId> {
    let mut out = Vec::with_capacity(columns.len());
    for id in columns {
        if !out.contains(id) {
            out.push(*id);
        }
    }
    if out.is_empty() {
        ColumnId::DEFAULT_VISIBLE.to_vec()
    } else {
        out
    }
}

/// `readColumnWidths` validity: finite, within 48..=900, rounded.
#[must_use]
pub fn sanitize_column_width(width: f64) -> Option<u32> {
    let min = metrics::COLUMN_WIDTH_MIN as f64;
    let max = metrics::COLUMN_WIDTH_MAX as f64;
    (width.is_finite() && width >= min && width <= max).then(|| width.round() as u32)
}

/// Clamp a dragged column width into 48..=900.
#[must_use]
pub fn clamp_column_width(width: f64) -> u32 {
    if !width.is_finite() {
        return metrics::COLUMN_WIDTH_MIN;
    }
    width.round().clamp(
        metrics::COLUMN_WIDTH_MIN as f64,
        metrics::COLUMN_WIDTH_MAX as f64,
    ) as u32
}

// ---------------------------------------------------------------------------
// Value types
// ---------------------------------------------------------------------------

/// Dock position for the read-only inspector pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InspectorPosition {
    Right,
    /// Fresh installs start with the inspector below the table.
    #[default]
    Below,
}

/// Collapsed flags of the sidebar Applications / Devices sections (both open by default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SidebarSections {
    /// `true` when the Applications section is collapsed.
    #[serde(default)]
    pub applications: bool,
    /// `true` when the Devices section is collapsed.
    #[serde(default)]
    pub devices: bool,
}

/// A pinned application entry in sidebar favorites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteApp {
    pub id: String,
    pub name: String,
}

/// Favorites pinned to the top of the sidebar (`sidebar-favorites.mjs`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Favorites {
    #[serde(default)]
    pub apps: Vec<FavoriteApp>,
    #[serde(default)]
    pub devices: Vec<String>,
    #[serde(default)]
    pub domains: Vec<String>,
}

/// Category of a pinned sidebar favorite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FavoriteKind {
    Apps,
    Devices,
    Domains,
}

fn is_valid_favorite_str(value: &str) -> bool {
    !value.is_empty() && value.chars().count() <= 512
}

impl Favorites {
    /// `readFavorites` validation and limits.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.apps.retain(|app| {
            !app.id.is_empty()
                && app.id.chars().count() <= 512
                && !app.name.is_empty()
                && app.name.chars().count() <= 200
        });
        self.apps.truncate(FAVORITES_LIMIT);
        self.devices.retain(|s| is_valid_favorite_str(s));
        self.devices.truncate(FAVORITES_LIMIT);
        self.domains.retain(|s| is_valid_favorite_str(s));
        self.domains.truncate(FAVORITES_LIMIT);
        self
    }

    /// Return `true` when no apps, devices, or domains are pinned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.apps.is_empty() && self.devices.is_empty() && self.domains.is_empty()
    }

    /// Return `true` when `id` is pinned under `kind`.
    #[must_use]
    pub fn contains(&self, kind: FavoriteKind, id: &str) -> bool {
        match kind {
            FavoriteKind::Apps => self.apps.iter().any(|app| app.id == id),
            FavoriteKind::Devices => self.devices.iter().any(|d| d == id),
            FavoriteKind::Domains => self.domains.iter().any(|d| d == id),
        }
    }

    /// `toggleFavorite`: remove when present, else append (keeping the newest 50).
    /// `name` is only used for applications.
    pub fn toggle(&mut self, kind: FavoriteKind, id: &str, name: &str) {
        fn keep_tail<T>(list: &mut Vec<T>) {
            if list.len() > FAVORITES_LIMIT {
                list.drain(..list.len() - FAVORITES_LIMIT);
            }
        }
        let present = self.contains(kind, id);
        match kind {
            FavoriteKind::Apps if present => self.apps.retain(|app| app.id != id),
            FavoriteKind::Apps => {
                self.apps.push(FavoriteApp {
                    id: id.to_string(),
                    name: name.to_string(),
                });
                keep_tail(&mut self.apps);
            }
            FavoriteKind::Devices | FavoriteKind::Domains => {
                let list = if kind == FavoriteKind::Devices {
                    &mut self.devices
                } else {
                    &mut self.domains
                };
                if present {
                    list.retain(|entry| entry != id);
                } else {
                    list.push(id.to_string());
                    keep_tail(list);
                }
            }
        }
    }
}

/// Device icon override (`deviceIcons`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeviceIcon {
    #[default]
    Auto,
    Android,
    Ios,
    Mac,
    Generic,
}

impl DeviceIcon {
    /// All icon override choices in UI order.
    pub const ALL: [DeviceIcon; 5] = [
        Self::Auto,
        Self::Android,
        Self::Ios,
        Self::Mac,
        Self::Generic,
    ];

    /// Human-readable label for the icon choice.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Automatic from captured traffic",
            Self::Android => "Android",
            Self::Ios => "iOS",
            Self::Mac => "Mac",
            Self::Generic => "Generic device",
        }
    }
}

/// A user label for a device id ("Saved on this Mac for this IP address.").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceLabel {
    pub name: String,
    /// `#rrggbb`.
    pub color: String,
    pub icon: DeviceIcon,
}

impl DeviceLabel {
    /// `readDeviceLabels` validation.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.name.chars().count() <= DEVICE_LABEL_NAME_MAX
            && self.color.len() == 7
            && self.color.starts_with('#')
            && self.color[1..].bytes().all(|b| b.is_ascii_hexdigit())
    }
}

/// Stable camelCase preference key for a [`WindowKind`].
#[must_use]
pub fn window_kind_key(kind: WindowKind) -> &'static str {
    match kind {
        WindowKind::Main => "main",
        WindowKind::DetachedInspector => "detachedInspector",
        WindowKind::Breakpoints => "breakpoints",
        WindowKind::Scripts => "scripts",
        WindowKind::Paused => "paused",
        WindowKind::Settings => "settings",
        WindowKind::ConnectDevice => "connectDevice",
        WindowKind::Tools => "tools",
        WindowKind::About => "about",
    }
}

const KNOWN_WINDOW_KIND_KEYS: [&str; 9] = [
    "main",
    "detachedInspector",
    "breakpoints",
    "scripts",
    "paused",
    "settings",
    "connectDevice",
    "tools",
    "about",
];

fn is_false(value: &bool) -> bool {
    !*value
}

/// Persisted screen-point geometry for a Streamglass window kind.
///
/// Coordinates are global top-left screen points matching GPUI's `Window::window_bounds()` and
/// `PlatformDisplay::visible_bounds()` (so monitors left of or above the primary display have
/// negative coordinates), paired with the display's persistent UUID so multi-monitor setups
/// restore onto the original screen when it is connected. Sizes are raw screen points (already
/// zoomed), not design pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedWindowBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub maximized: bool,
}

impl SavedWindowBounds {
    /// Validate finiteness and sane screen-point bounds (rejecting zero/corrupt or far-offscreen
    /// harness frames).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && (-8192.0..=16384.0).contains(&self.x)
            && (-8192.0..=16384.0).contains(&self.y)
            && (200.0..=16384.0).contains(&self.width)
            && (160.0..=16384.0).contains(&self.height)
            && self
                .display_uuid
                .as_ref()
                .is_none_or(|uuid| !uuid.is_empty() && uuid.len() <= 64)
    }

    /// Round coordinates to whole points and normalize empty display UUIDs; returns `None` if
    /// invalid.
    #[must_use]
    pub fn sanitized(mut self) -> Option<Self> {
        self.x = self.x.round();
        self.y = self.y.round();
        self.width = self.width.round();
        self.height = self.height.round();
        if self.display_uuid.as_deref().is_some_and(str::is_empty) {
            self.display_uuid = None;
        }
        self.is_valid().then_some(self)
    }

    /// Clamp saved geometry into a display's `visible_bounds` (in display-local top-left points),
    /// respecting minimum dimensions and non-resizable window sizes so restored windows are never
    /// stranded off-screen or behind the menu bar/dock.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn clamp_to_visible(
        &self,
        visible_x: f32,
        visible_y: f32,
        visible_w: f32,
        visible_h: f32,
        min_w: f32,
        min_h: f32,
        resizable: bool,
        fixed_w: f32,
        fixed_h: f32,
    ) -> (f32, f32, f32, f32) {
        if !visible_x.is_finite()
            || !visible_y.is_finite()
            || !visible_w.is_finite()
            || !visible_h.is_finite()
            || visible_w <= 0.0
            || visible_h <= 0.0
        {
            return (self.x, self.y, fixed_w, fixed_h);
        }
        let (width, height) = if resizable {
            let eff_min_w = min_w.min(visible_w);
            let eff_min_h = min_h.min(visible_h);
            (
                self.width.clamp(eff_min_w, visible_w),
                self.height.clamp(eff_min_h, visible_h),
            )
        } else {
            (fixed_w.min(visible_w), fixed_h.min(visible_h))
        };
        let max_x = (visible_x + visible_w - width).max(visible_x);
        let max_y = (visible_y + visible_h - height).max(visible_y);
        let x = self.x.clamp(visible_x, max_x);
        let y = self.y.clamp(visible_y, max_y);
        (x, y, width, height)
    }
}

// ---------------------------------------------------------------------------
// UiPreferences
// ---------------------------------------------------------------------------

/// Every persisted local UI preference with its renderer default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiPreferences {
    /// `theme` — default dark.
    #[serde(rename = "theme")]
    pub theme: ThemeMode,
    /// `streamglass.sidebar.pinned` — pinned unless `'0'` (default `true`, §M.4).
    #[serde(rename = "streamglass.sidebar.pinned")]
    pub sidebar_pinned: bool,
    /// `streamglass.sidebar.width` — 180..=420, default 216.
    #[serde(rename = "streamglass.sidebar.width")]
    pub sidebar_width: f32,
    /// `streamglass.sidebarSections.v1` — collapsed flags, both open.
    #[serde(rename = "streamglass.sidebarSections.v1")]
    pub sidebar_sections: SidebarSections,
    /// `streamglass.sidebar.favorites`.
    #[serde(rename = "streamglass.sidebar.favorites")]
    pub favorites: Favorites,
    /// `streamglass.domains.hidden` — at most 500 hosts, each 1..256 chars.
    #[serde(rename = "streamglass.domains.hidden")]
    pub hidden_domains: Vec<String>,
    /// `streamglass.inspector.position` — default below.
    #[serde(rename = "streamglass.inspector.position")]
    pub inspector_position: InspectorPosition,
    /// `streamglass.inspector.width` — default 440 (`Number(..) || 440`).
    #[serde(rename = "streamglass.inspector.width")]
    pub inspector_width: f32,
    /// `streamglass.inspector.height` — default 320 (`Number(..) || 320`).
    #[serde(rename = "streamglass.inspector.height")]
    pub inspector_height: f32,
    /// `streamglass.inspector.hidden` — default false.
    #[serde(rename = "streamglass.inspector.hidden")]
    pub inspector_hidden: bool,
    /// `streamglass.columns.v1` — ordered visible columns.
    #[serde(rename = "streamglass.columns.v1")]
    pub columns: Vec<ColumnId>,
    /// `streamglass.columnWidths.v1` — user-dragged widths, 48..=900.
    #[serde(rename = "streamglass.columnWidths.v1")]
    pub column_widths: BTreeMap<ColumnId, u32>,
    /// `streamglass.sslColumn.v1` — `'shown'` first-run flag (SSL column inserted once).
    #[serde(rename = "streamglass.sslColumn.v1")]
    pub ssl_column_shown: bool,
    /// `streamglass.fieldsColumn.v1` — `'shown'` once the Fields column was auto-added.
    #[serde(rename = "streamglass.fieldsColumn.v1")]
    pub fields_column_shown: bool,
    /// `streamglass.idColumn.v1` — set once the ID column was inserted first.
    #[serde(rename = "streamglass.idColumn.v1")]
    pub id_column_shown: bool,
    /// `streamglass.deviceLabels` — id to `{name,color,icon}`.
    #[serde(rename = "streamglass.deviceLabels")]
    pub device_labels: BTreeMap<String, DeviceLabel>,
    /// `streamglass.palette.recent.v1` — at most 6 command ids, newest first.
    #[serde(rename = "streamglass.palette.recent.v1")]
    pub palette_recent: Vec<String>,
    /// `streamglass.onboarding.v1` — `'done'`.
    #[serde(rename = "streamglass.onboarding.v1")]
    pub onboarding_done: bool,
    /// `streamglass.update.dismissed` — dismissed release version.
    #[serde(rename = "streamglass.update.dismissed")]
    pub update_dismissed: Option<String>,
    /// Interface zoom level (Electron `ui-zoom.json`), -2..=2 in 0.5 steps, default 0.
    #[serde(rename = "uiZoom")]
    pub ui_zoom: f32,
    /// macOS Liquid Glass chrome toggle, default `true`.
    #[serde(
        rename = "streamglass.appearance.glassChrome.v1",
        default = "default_true"
    )]
    pub glass_chrome: bool,
    /// Persisted window sizes and positions per [`WindowKind`] (Rust app only).
    /// Omitted when empty so default serialization keeps the exact 21 baseline keys.
    #[serde(
        rename = "streamglass.windowBounds.v1",
        default,
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub window_bounds: BTreeMap<String, SavedWindowBounds>,
    /// Device-first shell (off by default). Omitted while default, like `window_bounds`.
    #[serde(
        rename = "streamglass.deviceShell.v1",
        default,
        skip_serializing_if = "DeviceShellPrefs::is_default"
    )]
    pub device_shell: DeviceShellPrefs,
}

fn default_true() -> bool {
    true
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            sidebar_pinned: true,
            sidebar_width: metrics::SIDEBAR_WIDTH_DEFAULT,
            sidebar_sections: SidebarSections::default(),
            favorites: Favorites::default(),
            hidden_domains: Vec::new(),
            inspector_position: InspectorPosition::Below,
            inspector_width: metrics::INSPECTOR_WIDTH_DEFAULT,
            inspector_height: metrics::INSPECTOR_HEIGHT_DEFAULT,
            inspector_hidden: false,
            columns: ColumnId::DEFAULT_VISIBLE.to_vec(),
            column_widths: BTreeMap::new(),
            ssl_column_shown: false,
            fields_column_shown: false,
            id_column_shown: false,
            device_labels: BTreeMap::new(),
            palette_recent: Vec::new(),
            onboarding_done: false,
            update_dismissed: None,
            ui_zoom: 0.0,
            glass_chrome: true,
            window_bounds: BTreeMap::new(),
            device_shell: DeviceShellPrefs::default(),
        }
    }
}

fn field<T: DeserializeOwned>(object: &Map<String, Value>, key: &str) -> Option<T> {
    object
        .get(key)
        .and_then(|value| serde_json::from_value(value.clone()).ok())
}

impl UiPreferences {
    /// Lenient decode: each key independently falls back to its default.
    #[must_use]
    pub fn from_json_value(value: &Value) -> Self {
        let mut prefs = Self::default();
        let Some(object) = value.as_object() else {
            return prefs;
        };
        if let Some(v) = field(object, KEY_THEME) {
            prefs.theme = v;
        }
        if let Some(v) = field(object, KEY_SIDEBAR_PINNED) {
            prefs.sidebar_pinned = v;
        }
        if let Some(v) = field::<f64>(object, KEY_SIDEBAR_WIDTH) {
            prefs.sidebar_width = v as f32;
        }
        if let Some(v) = field(object, KEY_SIDEBAR_SECTIONS) {
            prefs.sidebar_sections = v;
        }
        if let Some(v) = field(object, KEY_FAVORITES) {
            prefs.favorites = v;
        } else if let Some(Value::Object(raw)) = object.get(KEY_FAVORITES) {
            prefs.favorites = favorites_from_loose(raw);
        }
        if let Some(Value::Array(items)) = object.get(KEY_HIDDEN_DOMAINS) {
            prefs.hidden_domains = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if let Some(v) = field(object, KEY_INSPECTOR_POSITION) {
            prefs.inspector_position = v;
        }
        if let Some(v) = field::<f64>(object, KEY_INSPECTOR_WIDTH) {
            prefs.inspector_width = v as f32;
        }
        if let Some(v) = field::<f64>(object, KEY_INSPECTOR_HEIGHT) {
            prefs.inspector_height = v as f32;
        }
        if let Some(v) = field(object, KEY_INSPECTOR_HIDDEN) {
            prefs.inspector_hidden = v;
        }
        if let Some(Value::Array(items)) = object.get(KEY_COLUMNS) {
            prefs.columns = items
                .iter()
                .filter_map(|v| v.as_str().and_then(ColumnId::parse))
                .collect();
        }
        if let Some(Value::Object(raw)) = object.get(KEY_COLUMN_WIDTHS) {
            prefs.column_widths = column_widths_from_json(raw);
        }
        if let Some(v) = field(object, KEY_SSL_COLUMN) {
            prefs.ssl_column_shown = v;
        }
        if let Some(v) = field(object, KEY_FIELDS_COLUMN) {
            prefs.fields_column_shown = v;
        }
        if let Some(v) = field(object, KEY_ID_COLUMN) {
            prefs.id_column_shown = v;
        }
        if let Some(Value::Object(raw)) = object.get(KEY_DEVICE_LABELS) {
            prefs.device_labels = raw
                .iter()
                .filter_map(|(id, v)| {
                    serde_json::from_value::<DeviceLabel>(v.clone())
                        .ok()
                        .map(|label| (id.clone(), label))
                })
                .collect();
        }
        if let Some(Value::Array(items)) = object.get(KEY_PALETTE_RECENT) {
            prefs.palette_recent = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if let Some(v) = field(object, KEY_ONBOARDING) {
            prefs.onboarding_done = v;
        }
        if let Some(v) = field::<Option<String>>(object, KEY_UPDATE_DISMISSED) {
            prefs.update_dismissed = v;
        }
        if let Some(v) = field::<f64>(object, KEY_UI_ZOOM) {
            prefs.ui_zoom = v as f32;
        }
        if let Some(v) = field(object, KEY_GLASS_CHROME) {
            prefs.glass_chrome = v;
        }
        if let Some(Value::Object(raw)) = object.get(KEY_WINDOW_BOUNDS) {
            prefs.window_bounds = raw
                .iter()
                .filter_map(|(kind, value)| {
                    let bounds = serde_json::from_value::<SavedWindowBounds>(value.clone()).ok()?;
                    Some((kind.clone(), bounds.sanitized()?))
                })
                .collect();
        }
        if let Some(raw) = object.get(KEY_DEVICE_SHELL) {
            prefs.device_shell = DeviceShellPrefs::from_json_value(raw);
        }
        prefs.sanitize();
        prefs
    }

    /// Decode raw Electron `localStorage` strings with the renderer's exact read semantics.
    /// Useful for one-time migration and parity tests.
    #[must_use]
    pub fn from_local_storage<'a>(get: impl Fn(&str) -> Option<&'a str>) -> Self {
        let mut prefs = Self::default();
        let json = |key: &str| get(key).and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        if let Some(theme) = get(KEY_THEME) {
            prefs.theme = ThemeMode::parse(theme);
        }
        prefs.sidebar_pinned = get(KEY_SIDEBAR_PINNED) != Some("0");
        // `value>=180&&value<=420?value:216`
        let width = get(KEY_SIDEBAR_WIDTH).map(js_number).unwrap_or(f64::NAN);
        prefs.sidebar_width = if (180.0..=420.0).contains(&width) {
            width as f32
        } else {
            metrics::SIDEBAR_WIDTH_DEFAULT
        };
        if let Some(Value::Object(raw)) = json(KEY_SIDEBAR_SECTIONS) {
            prefs.sidebar_sections = SidebarSections {
                applications: raw
                    .get("applications")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                devices: raw.get("devices").and_then(Value::as_bool).unwrap_or(false),
            };
        }
        if let Some(Value::Object(raw)) = json(KEY_FAVORITES) {
            prefs.favorites = favorites_from_loose(&raw);
        }
        if let Some(Value::Array(items)) = json(KEY_HIDDEN_DOMAINS) {
            prefs.hidden_domains = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        prefs.inspector_position = if get(KEY_INSPECTOR_POSITION) == Some("right") {
            InspectorPosition::Right
        } else {
            InspectorPosition::Below
        };
        // `Number(x) || default`: NaN and 0 fall back.
        let number_or = |key: &str, default: f32| {
            let n = get(key).map(js_number).unwrap_or(f64::NAN);
            if n.is_finite() && n != 0.0 {
                n as f32
            } else {
                default
            }
        };
        prefs.inspector_width = number_or(KEY_INSPECTOR_WIDTH, metrics::INSPECTOR_WIDTH_DEFAULT);
        prefs.inspector_height = number_or(KEY_INSPECTOR_HEIGHT, metrics::INSPECTOR_HEIGHT_DEFAULT);
        prefs.inspector_hidden = get(KEY_INSPECTOR_HIDDEN) == Some("1");
        if let Some(Value::Array(items)) = json(KEY_COLUMNS) {
            prefs.columns = items
                .iter()
                .filter_map(|v| v.as_str().and_then(ColumnId::parse))
                .collect();
        }
        if let Some(Value::Object(raw)) = json(KEY_COLUMN_WIDTHS) {
            prefs.column_widths = column_widths_from_json(&raw);
        }
        prefs.ssl_column_shown = get(KEY_SSL_COLUMN).is_some_and(|v| !v.is_empty());
        prefs.fields_column_shown = get(KEY_FIELDS_COLUMN).is_some_and(|v| !v.is_empty());
        if let Some(Value::Object(raw)) = json(KEY_DEVICE_LABELS) {
            prefs.device_labels = raw
                .iter()
                .filter_map(|(id, v)| {
                    serde_json::from_value::<DeviceLabel>(v.clone())
                        .ok()
                        .map(|label| (id.clone(), label))
                })
                .collect();
        }
        if let Some(Value::Array(items)) = json(KEY_PALETTE_RECENT) {
            prefs.palette_recent = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        prefs.onboarding_done = get(KEY_ONBOARDING) == Some("done");
        prefs.update_dismissed = get(KEY_UPDATE_DISMISSED).map(str::to_string);
        prefs.sanitize();
        prefs
    }

    /// Apply every renderer validation and clamp.
    pub fn sanitize(&mut self) {
        if !(self.sidebar_width.is_finite()
            && (metrics::SIDEBAR_WIDTH_MIN..=metrics::SIDEBAR_WIDTH_MAX)
                .contains(&self.sidebar_width))
        {
            self.sidebar_width = if self.sidebar_width.is_finite() {
                self.sidebar_width
                    .clamp(metrics::SIDEBAR_WIDTH_MIN, metrics::SIDEBAR_WIDTH_MAX)
            } else {
                metrics::SIDEBAR_WIDTH_DEFAULT
            };
        }
        self.favorites = std::mem::take(&mut self.favorites).sanitized();
        let mut seen = HashSet::new();
        self.hidden_domains.retain(|host| {
            !host.is_empty() && host.chars().count() < 256 && seen.insert(host.clone())
        });
        self.hidden_domains.truncate(HIDDEN_DOMAINS_LIMIT);
        if !self.inspector_width.is_finite() || self.inspector_width <= 0.0 {
            self.inspector_width = metrics::INSPECTOR_WIDTH_DEFAULT;
        }
        self.inspector_width = self.inspector_width.max(metrics::INSPECTOR_WIDTH_MIN);
        if !self.inspector_height.is_finite() || self.inspector_height <= 0.0 {
            self.inspector_height = metrics::INSPECTOR_HEIGHT_DEFAULT;
        }
        self.inspector_height = self.inspector_height.max(metrics::INSPECTOR_HEIGHT_MIN);
        self.columns = sanitize_columns(&self.columns);
        self.column_widths
            .retain(|_, width| sanitize_column_width(*width as f64).is_some());
        self.device_labels.retain(|_, label| label.is_valid());
        let mut seen = HashSet::new();
        self.palette_recent.retain(|id| seen.insert(id.clone()));
        self.palette_recent.truncate(PALETTE_RECENT_LIMIT);
        if let Some(version) = &self.update_dismissed
            && version.is_empty()
        {
            self.update_dismissed = None;
        }
        self.ui_zoom = clamp_ui_zoom(self.ui_zoom);
        self.window_bounds = std::mem::take(&mut self.window_bounds)
            .into_iter()
            .filter(|(key, _)| KNOWN_WINDOW_KIND_KEYS.contains(&key.as_str()))
            .filter_map(|(key, bounds)| Some((key, bounds.sanitized()?)))
            .take(MAX_WINDOW_BOUNDS)
            .collect();
        self.device_shell.sanitize();
    }

    /// Serialize to a [`serde_json::Value`] (falling back to `Value::Null` on error).
    #[must_use]
    pub fn to_json_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    // --- Mutators used by the store (each keeps invariants) ---

    /// Clamp and set `sidebar_width`.
    pub fn set_sidebar_width(&mut self, width: f32) {
        self.sidebar_width = clamp_sidebar_width(width);
    }

    /// Clamp and store a user-dragged column width.
    pub fn set_column_width(&mut self, column: ColumnId, width: f64) {
        self.column_widths.insert(column, clamp_column_width(width));
    }

    /// Remove any user override for `column`.
    pub fn reset_column_width(&mut self, column: ColumnId) {
        self.column_widths.remove(&column);
    }

    /// Look up persisted screen-point geometry for `kind`.
    #[must_use]
    pub fn window_bounds_for(&self, kind: WindowKind) -> Option<&SavedWindowBounds> {
        self.window_bounds.get(window_kind_key(kind))
    }

    /// Record sanitized screen-point geometry for `kind`. Returns `true` if the stored entry
    /// changed so callers can skip redundant disk writes.
    pub fn set_window_bounds(&mut self, kind: WindowKind, bounds: SavedWindowBounds) -> bool {
        let Some(sanitized) = bounds.sanitized() else {
            return false;
        };
        let key = window_kind_key(kind).to_string();
        if self.window_bounds.get(&key) == Some(&sanitized) {
            return false;
        }
        self.window_bounds.insert(key, sanitized);
        true
    }

    /// Add or remove `host` from `hidden_domains`.
    pub fn toggle_hidden_domain(&mut self, host: &str, hidden: bool) {
        self.hidden_domains.retain(|h| h != host);
        if hidden && !host.is_empty() {
            self.hidden_domains.push(host.to_string());
            self.hidden_domains.truncate(HIDDEN_DOMAINS_LIMIT);
        }
    }

    /// `pushRecent`: move `id` to the front, keep 6.
    pub fn push_palette_recent(&mut self, id: &str) {
        self.palette_recent.retain(|item| item != id);
        self.palette_recent.insert(0, id.to_string());
        self.palette_recent.truncate(PALETTE_RECENT_LIMIT);
    }

    /// `+0.5` / `-0.5` / reset to 0 within -2..=2; returns the new level.
    pub fn step_ui_zoom(&mut self, change: ZoomChange) -> f32 {
        self.ui_zoom = match change {
            ZoomChange::In => clamp_ui_zoom(self.ui_zoom + UI_ZOOM_STEP),
            ZoomChange::Out => clamp_ui_zoom(self.ui_zoom - UI_ZOOM_STEP),
            ZoomChange::Reset => 0.0,
        };
        self.ui_zoom
    }

    /// Chromium zoom factor for the level (`1.2^level`), used as `--ui-zoom`.
    #[must_use]
    pub fn ui_zoom_factor(&self) -> f32 {
        1.2f32.powf(self.ui_zoom)
    }

    /// First-run SSL column insertion (`App.tsx:197`): inserts `ssl` before `request` once.
    pub fn apply_ssl_column_first_run(&mut self) -> bool {
        if self.ssl_column_shown {
            return false;
        }
        self.ssl_column_shown = true;
        if self.columns.contains(&ColumnId::Ssl) {
            return true;
        }
        match self.columns.iter().position(|c| *c == ColumnId::Request) {
            Some(at) => self.columns.insert(at, ColumnId::Ssl),
            None => self.columns.push(ColumnId::Ssl),
        }
        true
    }

    /// First-run ID column insertion: shows the request number as the first column once, so
    /// existing column layouts gain it too. Later the user can hide or move it.
    pub fn apply_id_column_first_run(&mut self) -> bool {
        if self.id_column_shown {
            return false;
        }
        self.id_column_shown = true;
        if !self.columns.contains(&ColumnId::Id) {
            self.columns.insert(0, ColumnId::Id);
        }
        true
    }

    /// Fields column auto-add (`App.tsx:198`) once custom fields exist.
    pub fn apply_fields_column_first_run(&mut self, has_fields: bool) -> bool {
        if self.fields_column_shown || !has_fields {
            return false;
        }
        self.fields_column_shown = true;
        if !self.columns.contains(&ColumnId::Fields) {
            self.columns.push(ColumnId::Fields);
        }
        true
    }
}

/// Direction for stepping interface zoom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomChange {
    In,
    Out,
    Reset,
}

/// Clamp a zoom level into `-2.0..=2.0`, falling back to `0.0` when non-finite.
#[must_use]
pub fn clamp_ui_zoom(level: f32) -> f32 {
    if level.is_finite() {
        level.clamp(UI_ZOOM_MIN, UI_ZOOM_MAX)
    } else {
        0.0
    }
}

/// Sidebar width clamp (drag and keyboard both use 180..=420 per §M.2).
#[must_use]
pub fn clamp_sidebar_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(metrics::SIDEBAR_WIDTH_MIN, metrics::SIDEBAR_WIDTH_MAX)
    } else {
        metrics::SIDEBAR_WIDTH_DEFAULT
    }
}

/// Right inspector: 320..=(window_width-400), falling back to default when non-finite.
#[must_use]
pub fn clamp_inspector_width(width: f32, window_width: f32) -> f32 {
    let max = if window_width.is_finite() {
        (window_width - metrics::INSPECTOR_WIDTH_WINDOW_RESERVE).max(metrics::INSPECTOR_WIDTH_MIN)
    } else {
        metrics::INSPECTOR_WIDTH_DEFAULT
    };
    if width.is_finite() {
        width.clamp(metrics::INSPECTOR_WIDTH_MIN, max)
    } else {
        metrics::INSPECTOR_WIDTH_DEFAULT.min(max)
    }
}

/// Below inspector: 180..=(window_height-220), falling back to default when non-finite.
#[must_use]
pub fn clamp_inspector_height(height: f32, window_height: f32) -> f32 {
    let max = if window_height.is_finite() {
        (window_height - metrics::INSPECTOR_HEIGHT_WINDOW_RESERVE)
            .max(metrics::INSPECTOR_HEIGHT_MIN)
    } else {
        metrics::INSPECTOR_HEIGHT_DEFAULT
    };
    if height.is_finite() {
        height.clamp(metrics::INSPECTOR_HEIGHT_MIN, max)
    } else {
        metrics::INSPECTOR_HEIGHT_DEFAULT.min(max)
    }
}

/// `Number(string)` for the subset of inputs localStorage holds.
fn js_number(raw: &str) -> f64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    trimmed.parse().unwrap_or(f64::NAN)
}

fn favorites_from_loose(raw: &Map<String, Value>) -> Favorites {
    let strings = |key: &str| -> Vec<String> {
        raw.get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    let apps = raw
        .get("apps")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| {
                    Some(FavoriteApp {
                        id: v.get("id")?.as_str()?.to_string(),
                        name: v.get("name")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Favorites {
        apps,
        devices: strings("devices"),
        domains: strings("domains"),
    }
    .sanitized()
}

fn column_widths_from_json(raw: &Map<String, Value>) -> BTreeMap<ColumnId, u32> {
    raw.iter()
        .filter_map(|(id, width)| {
            let column = ColumnId::parse(id)?;
            let width = sanitize_column_width(width.as_f64()?)?;
            Some((column, width))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

/// Errors from writing preferences. Reads never fail (they fall back to defaults).
#[derive(Debug)]
#[must_use]
pub enum PrefsError {
    Io(io::Error),
    Encode(serde_json::Error),
}

impl fmt::Display for PrefsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "could not save UI preferences: {e}"),
            Self::Encode(e) => write!(f, "could not encode UI preferences: {e}"),
        }
    }
}

impl StdError for PrefsError {}

impl From<io::Error> for PrefsError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Path to `ui-preferences.json` inside `data_dir`.
#[must_use]
pub fn preferences_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PREFERENCES_FILE)
}

/// Path to `ui-zoom.json` inside `data_dir`.
#[must_use]
pub fn electron_zoom_path(data_dir: &Path) -> PathBuf {
    data_dir.join(ELECTRON_ZOOM_FILE)
}

#[cfg(unix)]
fn apply_private_file_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt as _;
    options.mode(0o600);
}

#[cfg(not(unix))]
fn apply_private_file_mode(_options: &mut OpenOptions) {}

fn write_private_atomic(data_dir: &Path, filename: &str, bytes: &[u8]) -> Result<(), PrefsError> {
    use std::io::Write as _;

    fs::create_dir_all(data_dir)?;
    let path = data_dir.join(filename);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = data_dir.join(format!(
        ".{filename}.{}.{nanos}.{seq}.tmp",
        std::process::id()
    ));
    let result = (|| -> Result<(), PrefsError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        apply_private_file_mode(&mut options);
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Load from `<data_dir>/ui-preferences.json` (plus newer or fallback `<data_dir>/ui-zoom.json`);
/// missing or corrupt files yield defaults.
#[must_use]
pub fn load_preferences(data_dir: &Path) -> UiPreferences {
    let path = preferences_path(data_dir);
    let (mut prefs, prefs_mtime) = match fs::read(&path) {
        Ok(bytes) => {
            let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
            let loaded = match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) => UiPreferences::from_json_value(&value),
                Err(error) => {
                    tracing::warn!(?path, %error, "ignoring unreadable UI preferences");
                    UiPreferences::default()
                }
            };
            (loaded, mtime)
        }
        Err(_) => (UiPreferences::default(), None),
    };

    let zoom_path = electron_zoom_path(data_dir);
    if let Ok(bytes) = fs::read(&zoom_path)
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
        && let Some(level) = value.get("level").and_then(Value::as_f64)
        && level.is_finite()
    {
        let zoom_mtime = fs::metadata(&zoom_path).and_then(|m| m.modified()).ok();
        let should_apply = match (prefs_mtime, zoom_mtime) {
            (None, _) => true,
            (Some(pm), Some(zm)) => zm > pm,
            (Some(_), None) => false,
        };
        if should_apply {
            prefs.ui_zoom = clamp_ui_zoom(level as f32);
        }
    }

    prefs
}

/// Atomically write `<data_dir>/ui-preferences.json` and sync `<data_dir>/ui-zoom.json` for
/// Electron parity (mode 0600 on Unix).
pub fn save_preferences(data_dir: &Path, prefs: &UiPreferences) -> Result<(), PrefsError> {
    let bytes = serde_json::to_vec_pretty(prefs).map_err(PrefsError::Encode)?;
    write_private_atomic(data_dir, PREFERENCES_FILE, &bytes)?;
    let zoom_bytes =
        serde_json::to_vec(&serde_json::json!({ "level": clamp_ui_zoom(prefs.ui_zoom) }))
            .map_err(PrefsError::Encode)?;
    write_private_atomic(data_dir, ELECTRON_ZOOM_FILE, &zoom_bytes)
}

#[derive(Default)]
struct WriterQueue {
    pending: BTreeMap<PathBuf, UiPreferences>,
    writing: bool,
    shutdown: bool,
}

struct WriterShared {
    queue: Mutex<WriterQueue>,
    wake: Condvar,
    idle: Condvar,
}

/// Serialized, coalescing background preferences writer so UI foreground interactions never
/// block on `fsync`/atomic file renames.
pub struct BackgroundPrefsWriter {
    shared: Arc<WriterShared>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for BackgroundPrefsWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundPrefsWriter")
            .finish_non_exhaustive()
    }
}

impl BackgroundPrefsWriter {
    /// Start the dedicated background preferences writer thread.
    #[must_use]
    pub fn new() -> Self {
        let shared = Arc::new(WriterShared {
            queue: Mutex::new(WriterQueue::default()),
            wake: Condvar::new(),
            idle: Condvar::new(),
        });
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("streamglass-prefs-writer".into())
            .spawn(move || Self::run(&worker_shared))
            .ok();
        Self { shared, worker }
    }

    fn run(shared: &WriterShared) {
        loop {
            let next = {
                let mut guard = shared.queue.lock();
                loop {
                    if let Some(entry) = guard.pending.pop_first() {
                        guard.writing = true;
                        break Some(entry);
                    }
                    guard.writing = false;
                    shared.idle.notify_all();
                    if guard.shutdown {
                        break None;
                    }
                    shared.wake.wait(&mut guard);
                }
            };
            let Some((dir, prefs)) = next else {
                break;
            };
            if let Err(error) = save_preferences(&dir, &prefs) {
                tracing::warn!(?dir, %error, "background preferences save failed");
            }
        }
    }

    /// Queue a preferences snapshot for asynchronous persistence, coalescing pending writes to
    /// the same directory. Falls back to synchronous save if the worker thread could not spawn.
    pub fn enqueue(&self, data_dir: PathBuf, prefs: UiPreferences) -> Result<(), PrefsError> {
        if self.worker.is_none() {
            return save_preferences(&data_dir, &prefs);
        }
        let mut guard = self.shared.queue.lock();
        guard.pending.insert(data_dir, prefs);
        self.shared.wake.notify_one();
        Ok(())
    }

    /// Block until all currently queued preference writes finish.
    pub fn flush(&self) {
        if self.worker.is_none() {
            return;
        }
        let mut guard = self.shared.queue.lock();
        while !guard.pending.is_empty() || guard.writing {
            self.shared.idle.wait(&mut guard);
        }
    }
}

impl Default for BackgroundPrefsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BackgroundPrefsWriter {
    fn drop(&mut self) {
        {
            let mut guard = self.shared.queue.lock();
            guard.shutdown = true;
            self.shared.wake.notify_one();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Owns the preferences and their file location.
#[derive(Debug, Clone)]
pub struct PreferencesStore {
    data_dir: PathBuf,
    prefs: UiPreferences,
}

impl PreferencesStore {
    /// Load preferences from `data_dir`, falling back to defaults on missing or invalid data.
    #[must_use]
    pub fn load(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        let prefs = load_preferences(&data_dir);
        Self { data_dir, prefs }
    }

    /// Return the directory containing the preference files.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Return the full path to `ui-preferences.json`.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        preferences_path(&self.data_dir)
    }

    /// Return the current preferences snapshot.
    #[must_use]
    pub fn get(&self) -> &UiPreferences {
        &self.prefs
    }

    /// Return the current preferences snapshot.
    #[must_use]
    pub fn prefs(&self) -> &UiPreferences {
        &self.prefs
    }

    /// Mutate, sanitize and persist synchronously.
    pub fn update<R>(
        &mut self,
        edit: impl FnOnce(&mut UiPreferences) -> R,
    ) -> Result<R, PrefsError> {
        let result = edit(&mut self.prefs);
        self.prefs.sanitize();
        save_preferences(&self.data_dir, &self.prefs)?;
        Ok(result)
    }

    /// Persist the current preferences synchronously.
    pub fn save(&self) -> Result<(), PrefsError> {
        save_preferences(&self.data_dir, &self.prefs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "streamglass-ui-prefs-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_match_spec_section_l() {
        let p = UiPreferences::default();
        assert_eq!(p.theme, ThemeMode::Dark);
        assert!(p.sidebar_pinned);
        assert_eq!(p.sidebar_width, 216.0);
        assert_eq!(
            p.sidebar_sections,
            SidebarSections {
                applications: false,
                devices: false
            }
        );
        assert!(p.favorites.is_empty());
        assert!(p.hidden_domains.is_empty());
        assert_eq!(p.inspector_position, InspectorPosition::Below);
        assert_eq!(p.inspector_width, 440.0);
        assert_eq!(p.inspector_height, 320.0);
        assert!(!p.inspector_hidden);
        assert_eq!(
            p.columns.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
            ["method", "request", "time", "ssl", "device", "fields"]
        );
        assert!(p.column_widths.is_empty());
        assert!(!p.ssl_column_shown && !p.fields_column_shown);
        assert!(p.device_labels.is_empty());
        assert!(p.palette_recent.is_empty());
        assert!(!p.onboarding_done);
        assert_eq!(p.update_dismissed, None);
        assert_eq!(p.ui_zoom, 0.0);
    }

    #[test]
    fn serialized_file_uses_all_18_keys_plus_zoom() {
        let value = UiPreferences::default().to_json_value();
        let object = value.as_object().unwrap();
        for key in LOCAL_STORAGE_KEYS {
            assert!(object.contains_key(key), "missing {key}");
        }
        assert!(object.contains_key(KEY_UI_ZOOM));
        assert!(object.contains_key(KEY_ID_COLUMN));
        assert!(object.contains_key(KEY_GLASS_CHROME));
        assert_eq!(object.len(), 21);
        assert_eq!(object[KEY_THEME], "dark");
        assert_eq!(object[KEY_INSPECTOR_POSITION], "below");
    }

    #[test]
    fn round_trip_save_and_load() {
        let dir = temp_dir("roundtrip");
        let mut prefs = UiPreferences {
            theme: ThemeMode::Light,
            sidebar_pinned: false,
            sidebar_width: 300.0,
            sidebar_sections: SidebarSections {
                applications: true,
                devices: false,
            },
            hidden_domains: vec!["ads.example.com".into()],
            inspector_position: InspectorPosition::Below,
            inspector_width: 500.0,
            inspector_height: 260.0,
            inspector_hidden: true,
            columns: vec![ColumnId::Status, ColumnId::Request],
            ssl_column_shown: true,
            fields_column_shown: true,
            onboarding_done: true,
            update_dismissed: Some("1.1.5".into()),
            ui_zoom: 1.5,
            ..UiPreferences::default()
        };
        prefs.set_column_width(ColumnId::Host, 260.4);
        prefs
            .favorites
            .toggle(FavoriteKind::Apps, "com.example.app", "Example");
        prefs
            .favorites
            .toggle(FavoriteKind::Domains, "api.example.com", "");
        prefs.device_labels.insert(
            "192.168.1.20".into(),
            DeviceLabel {
                name: "Test phone".into(),
                color: "#3ecf8e".into(),
                icon: DeviceIcon::Ios,
            },
        );
        prefs.push_palette_recent("lab-replay");
        save_preferences(&dir, &prefs).unwrap();
        let loaded = load_preferences(&dir);
        assert_eq!(loaded, prefs);
        assert_eq!(loaded.column_widths[&ColumnId::Host], 260);
        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_or_corrupt_file_gives_defaults() {
        let dir = temp_dir("corrupt");
        assert_eq!(load_preferences(&dir), UiPreferences::default());
        fs::write(preferences_path(&dir), b"{not json").unwrap();
        assert_eq!(load_preferences(&dir), UiPreferences::default());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn lenient_per_key_fallback_and_clamping() {
        let value = serde_json::json!({
            "theme": "purple",
            "streamglass.sidebar.pinned": "nope",
            "streamglass.sidebar.width": 999,
            "streamglass.inspector.width": -5,
            "streamglass.inspector.height": 50,
            "streamglass.columns.v1": ["bogus", "status", "status", "method"],
            "streamglass.columnWidths.v1": {"method": 47, "host": 900, "nope": 100, "path": 120.6},
            "streamglass.deviceLabels": {
                "a": {"name": "ok", "color": "#AbCdEf", "icon": "mac"},
                "b": {"name": "bad", "color": "red", "icon": "mac"},
                "c": {"name": "bad icon", "color": "#000000", "icon": "phone"}
            },
            "streamglass.palette.recent.v1": ["a","b","a","c","d","e","f","g"],
            "streamglass.domains.hidden": ["x.com", "", "x.com", 5],
            "uiZoom": 9
        });
        let p = UiPreferences::from_json_value(&value);
        assert_eq!(p.theme, ThemeMode::Dark);
        assert!(p.sidebar_pinned);
        assert_eq!(p.sidebar_width, 420.0);
        assert_eq!(p.inspector_width, 440.0);
        assert_eq!(p.inspector_height, 180.0);
        assert_eq!(p.columns, vec![ColumnId::Status, ColumnId::Method]);
        assert_eq!(p.column_widths.len(), 2);
        assert_eq!(p.column_widths[&ColumnId::Path], 121);
        assert_eq!(p.device_labels.keys().collect::<Vec<_>>(), ["a"]);
        assert_eq!(p.palette_recent, ["a", "b", "c", "d", "e", "f"]);
        assert_eq!(p.hidden_domains, ["x.com"]);
        assert_eq!(p.ui_zoom, 2.0);
        // Empty column list falls back to the defaults.
        let p = UiPreferences::from_json_value(&serde_json::json!({"streamglass.columns.v1": []}));
        assert_eq!(p.columns, ColumnId::DEFAULT_VISIBLE.to_vec());
    }

    #[test]
    fn legacy_local_storage_semantics() {
        let mut raw = HashMap::new();
        raw.insert(KEY_THEME, "light");
        raw.insert(KEY_SIDEBAR_PINNED, "0");
        raw.insert(KEY_SIDEBAR_WIDTH, "150");
        raw.insert(KEY_INSPECTOR_POSITION, "below");
        raw.insert(KEY_INSPECTOR_WIDTH, "0");
        raw.insert(KEY_INSPECTOR_HIDDEN, "1");
        raw.insert(KEY_COLUMNS, r#"["method","request","status","duration"]"#);
        raw.insert(KEY_SSL_COLUMN, "shown");
        raw.insert(KEY_ONBOARDING, "done");
        raw.insert(KEY_UPDATE_DISMISSED, "1.2.0");
        raw.insert(KEY_SIDEBAR_SECTIONS, r#"{"devices":true}"#);
        raw.insert(
            KEY_FAVORITES,
            r#"{"apps":[{"id":"a","name":"A"},{"id":"","name":"B"},{"id":"c","name":""},{"id":1}],"devices":["d"],"domains":[""]}"#,
        );
        let p = UiPreferences::from_local_storage(|k| raw.get(k).copied());
        assert_eq!(p.theme, ThemeMode::Light);
        assert!(!p.sidebar_pinned);
        assert_eq!(
            p.sidebar_width, 216.0,
            "out-of-range width resets to default"
        );
        assert_eq!(p.inspector_position, InspectorPosition::Below);
        assert_eq!(p.inspector_width, 440.0, "Number('0') || 440");
        assert!(p.inspector_hidden);
        assert_eq!(p.columns.len(), 4);
        assert!(p.ssl_column_shown && !p.fields_column_shown);
        assert!(p.onboarding_done);
        assert_eq!(p.update_dismissed.as_deref(), Some("1.2.0"));
        assert_eq!(
            p.sidebar_sections,
            SidebarSections {
                applications: false,
                devices: true
            }
        );
        assert_eq!(p.favorites.apps.len(), 1);
        assert_eq!(p.favorites.devices, ["d"]);
        assert!(p.favorites.domains.is_empty());
        // Nothing stored: pinned unless '0'.
        let empty = UiPreferences::from_local_storage(|_| None);
        assert_eq!(empty, UiPreferences::default());
    }

    #[test]
    fn mutators_keep_invariants() {
        let mut p = UiPreferences::default();
        p.set_sidebar_width(100.0);
        assert_eq!(p.sidebar_width, 180.0);
        p.set_column_width(ColumnId::Method, 2000.0);
        assert_eq!(p.column_widths[&ColumnId::Method], 900);
        p.set_column_width(ColumnId::Method, 10.0);
        assert_eq!(p.column_widths[&ColumnId::Method], 48);
        p.reset_column_width(ColumnId::Method);
        assert!(p.column_widths.is_empty());
        for _ in 0..10 {
            p.step_ui_zoom(ZoomChange::In);
        }
        assert_eq!(p.ui_zoom, 2.0);
        assert_eq!(p.step_ui_zoom(ZoomChange::Reset), 0.0);
        assert!((p.ui_zoom_factor() - 1.0).abs() < 1e-6);
        for i in 0..8 {
            p.push_palette_recent(&format!("cmd-{i}"));
        }
        assert_eq!(p.palette_recent.len(), 6);
        assert_eq!(p.palette_recent[0], "cmd-7");
        let mut favs = Favorites::default();
        favs.toggle(FavoriteKind::Devices, "dev", "");
        assert!(favs.contains(FavoriteKind::Devices, "dev"));
        favs.toggle(FavoriteKind::Devices, "dev", "");
        assert!(!favs.contains(FavoriteKind::Devices, "dev"));
        for i in 0..60 {
            favs.toggle(FavoriteKind::Domains, &format!("h{i}.com"), "");
        }
        assert_eq!(favs.domains.len(), 50);
        assert_eq!(favs.domains[0], "h10.com");
    }

    #[test]
    fn first_run_column_flags() {
        let mut p = UiPreferences {
            columns: vec![ColumnId::Method, ColumnId::Request, ColumnId::Status],
            ..UiPreferences::default()
        };
        assert!(p.apply_ssl_column_first_run());
        assert_eq!(
            p.columns,
            vec![
                ColumnId::Method,
                ColumnId::Ssl,
                ColumnId::Request,
                ColumnId::Status
            ]
        );
        assert!(!p.apply_ssl_column_first_run());
        assert!(!p.apply_fields_column_first_run(false));
        assert!(p.apply_fields_column_first_run(true));
        assert_eq!(p.columns.last(), Some(&ColumnId::Fields));
        assert!(p.apply_id_column_first_run());
        assert_eq!(p.columns.first(), Some(&ColumnId::Id));
        p.columns.retain(|c| *c != ColumnId::Id);
        assert!(
            !p.apply_id_column_first_run(),
            "a hidden ID column stays hidden"
        );
        assert!(!p.columns.contains(&ColumnId::Id));
    }

    #[test]
    fn inspector_clamps_follow_window_size_and_guard_nan() {
        assert_eq!(clamp_inspector_width(1000.0, 1200.0), 800.0);
        assert_eq!(clamp_inspector_width(100.0, 1200.0), 320.0);
        assert_eq!(clamp_inspector_width(500.0, 600.0), 320.0);
        assert_eq!(clamp_inspector_width(f32::NAN, 1200.0), 440.0);
        assert_eq!(clamp_inspector_width(400.0, f32::NAN), 400.0);
        assert_eq!(clamp_inspector_height(900.0, 900.0), 680.0);
        assert_eq!(clamp_inspector_height(10.0, 900.0), 180.0);
        assert_eq!(clamp_inspector_height(f32::NAN, 900.0), 320.0);
        assert_eq!(clamp_inspector_height(250.0, f32::NAN), 250.0);
        assert_eq!(clamp_sidebar_width(f32::NAN), 216.0);
    }

    #[test]
    fn column_id_from_str_matches_parse() {
        assert_eq!("serverTime".parse::<ColumnId>(), Ok(ColumnId::ServerTime));
        assert!("nope".parse::<ColumnId>().is_err());
    }

    #[test]
    fn preferences_store_update_persists() {
        let dir = temp_dir("store");
        let mut store = PreferencesStore::load(&dir);
        store.update(|p| p.theme = ThemeMode::Light).unwrap();
        assert_eq!(PreferencesStore::load(&dir).get().theme, ThemeMode::Light);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_writer_coalesces_and_flushes() {
        let dir = temp_dir("bg-writer");
        let writer = BackgroundPrefsWriter::new();
        let mut first = UiPreferences::default();
        first.theme = ThemeMode::Light;
        let mut second = UiPreferences::default();
        second.sidebar_width = 300.0;
        writer.enqueue(dir.clone(), first).unwrap();
        writer.enqueue(dir.clone(), second.clone()).unwrap();
        writer.flush();
        assert_eq!(load_preferences(&dir), second);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn ui_zoom_syncs_bidirectionally_with_electron_file() {
        let dir = temp_dir("zoom-sync");
        fs::create_dir_all(&dir).unwrap();

        // Electron writes ui-zoom.json without ui-preferences.json present.
        fs::write(electron_zoom_path(&dir), r#"{"level":1.0}"#).unwrap();
        assert_eq!(load_preferences(&dir).ui_zoom, 1.0);

        // Rust save_preferences writes ui-zoom.json with {level} for Electron.
        let mut prefs = UiPreferences::default();
        prefs.ui_zoom = -0.5;
        save_preferences(&dir, &prefs).unwrap();
        let zoom_raw: Value =
            serde_json::from_str(&fs::read_to_string(electron_zoom_path(&dir)).unwrap()).unwrap();
        assert_eq!(zoom_raw.get("level").and_then(Value::as_f64), Some(-0.5));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn glass_chrome_defaults_true_round_trips_and_falls_back_leniently() {
        let mut prefs = UiPreferences::default();
        assert!(prefs.glass_chrome);

        prefs.glass_chrome = false;
        let round_trip = UiPreferences::from_json_value(&prefs.to_json_value());
        assert!(!round_trip.glass_chrome);

        let hostile = UiPreferences::from_json_value(&serde_json::json!({
            KEY_GLASS_CHROME: "invalid"
        }));
        assert!(hostile.glass_chrome);
    }

    #[test]
    fn device_shell_is_off_by_default_omitted_until_used_and_round_trips() {
        let prefs = UiPreferences::default();
        assert!(!prefs.device_shell.enabled);
        assert!(
            !prefs
                .to_json_value()
                .as_object()
                .unwrap()
                .contains_key(KEY_DEVICE_SHELL)
        );

        let mut on = UiPreferences::default();
        on.device_shell.enabled = true;
        on.device_shell.section = crate::shell::ShellSection::Overview;
        on.device_shell.device = Some("ios-simulator:ABC".into());
        let value = on.to_json_value();
        assert!(value.as_object().unwrap().contains_key(KEY_DEVICE_SHELL));
        assert_eq!(UiPreferences::from_json_value(&value), on);

        let hostile = UiPreferences::from_json_value(&serde_json::json!({
            KEY_DEVICE_SHELL: ["on"]
        }));
        assert!(!hostile.device_shell.enabled);
    }

    #[test]
    fn window_bounds_round_trip_lenient_decode_and_clamping() {
        let mut prefs = UiPreferences::default();
        assert!(prefs.window_bounds.is_empty());
        assert_eq!(prefs.to_json_value().as_object().unwrap().len(), 21);

        let main = SavedWindowBounds {
            x: 120.4,
            y: 44.6,
            width: 1400.2,
            height: 860.8,
            display_uuid: Some("display-uuid-1".into()),
            maximized: false,
        };
        assert!(prefs.set_window_bounds(WindowKind::Main, main.clone()));
        // Re-setting equivalent rounded bounds is a no-op.
        assert!(!prefs.set_window_bounds(WindowKind::Main, main));
        let stored = prefs.window_bounds_for(WindowKind::Main).unwrap();
        assert_eq!(stored.x, 120.0);
        assert_eq!(stored.y, 45.0);
        assert_eq!(stored.width, 1400.0);
        assert_eq!(stored.height, 861.0);

        let round_trip = UiPreferences::from_json_value(&prefs.to_json_value());
        assert_eq!(round_trip, prefs);

        // Corrupt/offscreen/unknown entries are dropped leniently without losing valid entries.
        let mixed = UiPreferences::from_json_value(&serde_json::json!({
            KEY_WINDOW_BOUNDS: {
                "main": { "x": 80, "y": 40, "width": 1200, "height": 800, "displayUuid": "abc" },
                "tools": { "x": -10000, "y": -10000, "width": 800, "height": 600 },
                "settings": { "x": 0, "y": 0, "width": 50, "height": 50 },
                "bogusKind": { "x": 10, "y": 10, "width": 800, "height": 600 },
                "about": "not-an-object"
            }
        }));
        assert_eq!(mixed.window_bounds.len(), 1);
        assert!(mixed.window_bounds_for(WindowKind::Main).is_some());

        // Clamping keeps windows on-screen and respects non-resizable dimensions.
        let wide = SavedWindowBounds {
            x: 1800.0,
            y: -10.0,
            width: 1600.0,
            height: 1000.0,
            display_uuid: None,
            maximized: false,
        };
        assert_eq!(
            wide.clamp_to_visible(0.0, 25.0, 1440.0, 825.0, 900.0, 600.0, true, 1480.0, 940.0),
            (0.0, 25.0, 1440.0, 825.0)
        );
        let shifted = SavedWindowBounds {
            x: 1000.0,
            y: 300.0,
            width: 800.0,
            height: 700.0,
            display_uuid: None,
            maximized: false,
        };
        assert_eq!(
            shifted.clamp_to_visible(0.0, 25.0, 1440.0, 825.0, 600.0, 400.0, true, 1100.0, 850.0),
            (640.0, 150.0, 800.0, 700.0)
        );
        assert_eq!(
            shifted.clamp_to_visible(0.0, 25.0, 1440.0, 825.0, 380.0, 560.0, false, 380.0, 560.0),
            (1000.0, 290.0, 380.0, 560.0)
        );
    }
}
