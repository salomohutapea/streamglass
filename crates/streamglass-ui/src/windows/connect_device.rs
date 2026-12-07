//! Connect a Device window (`ConnectDevice.tsx`, `ThisMacPage.tsx`, `RealDevicePage.tsx`,
//! `WifiGuide.tsx`, `AutomatedPage.tsx`, `DeviceCard.tsx`, `DeviceOptions.tsx`, 860×760, spec §3.G).
//!
//! Platform segmented control (This Mac | iOS | Android) sits right-aligned in the navigation row,
//! level with the "Real device" / "Simulator"/"Emulator" sub-tabs (iOS/Android only). The whole
//! 46px header is a drag region. Inventory is watched only while the window is open
//! (`devices_watch(true)` on open, `false` on release). All device changes go through the
//! engine's device service; evidence of working setup comes from live captures.

use std::time::Duration;

use crate::components::TooltipText as _;
use crate::zoom::{fixed_px, px};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnyElement, App, Bounds, ClickEvent, Context, Div, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, canvas, div, fill, point,
    pulsating_between, size,
};
use serde_json::{Value, json};
use streamglass_core::{SettingsUpdate, StateRow};
use streamglass_platform::adb_pairing::PairingState;
use streamglass_platform::device_inventory::{
    AndroidDevice, AndroidImage, AndroidKind, AndroidTransport,
};
use streamglass_platform::device_setup::{
    BootedSimulator, DeviceConnection, DeviceInventory, MetroMode,
};
use streamglass_platform::devices::DeviceListResponse;

use super::ui;
use crate::actions::{CloseAuxWindow, contexts};
use crate::bridge::{
    BridgeError, BridgeResult, SettingsSection, SetupPage, UiBackendBridge, UtilityWindowRoute,
};
use crate::menu::MenuWindowRole;
use crate::theme::{Color, StreamglassPalette, radii, space, typography};

/// Phone setup site / certificate page port is served by the engine; the QR encodes its URL.
pub const QR_QUIET_ZONE: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Ios,
    Android,
}

impl Platform {
    pub const ALL: [Platform; 3] = [Self::Mac, Self::Ios, Self::Android];
    pub fn label(self) -> &'static str {
        match self {
            Self::Mac => "This Mac",
            Self::Ios => "iOS",
            Self::Android => "Android",
        }
    }
    pub fn of(page: SetupPage) -> Self {
        match page {
            SetupPage::Mac => Self::Mac,
            SetupPage::IosDevice | SetupPage::IosSimulator => Self::Ios,
            SetupPage::AndroidDevice | SetupPage::AndroidEmulator => Self::Android,
        }
    }
    /// Mobile platforms open on Real device.
    pub fn page(self, automated: bool) -> SetupPage {
        match (self, automated) {
            (Self::Mac, _) => SetupPage::Mac,
            (Self::Ios, false) => SetupPage::IosDevice,
            (Self::Ios, true) => SetupPage::IosSimulator,
            (Self::Android, false) => SetupPage::AndroidDevice,
            (Self::Android, true) => SetupPage::AndroidEmulator,
        }
    }
}

pub fn is_automated(page: SetupPage) -> bool {
    matches!(page, SetupPage::IosSimulator | SetupPage::AndroidEmulator)
}

// ---------------------------------------------------------------------------
// QR matrix
// ---------------------------------------------------------------------------

/// Dark/light modules of a QR code, row-major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    pub width: usize,
    pub modules: Vec<bool>,
}

impl QrMatrix {
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        x < self.width && y < self.width && self.modules[y * self.width + x]
    }
}

pub fn qr_matrix(text: &str) -> Option<QrMatrix> {
    let code =
        qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M).ok()?;
    let width = code.width();
    Some(QrMatrix {
        width,
        modules: code
            .to_colors()
            .into_iter()
            .map(|c| c == qrcode::Color::Dark)
            .collect(),
    })
}

/// The QR as a GPUI pixel grid (one quad per dark module) on the QR background with a quiet zone.
pub fn qr_element(matrix: QrMatrix, side: f32, p: &StreamglassPalette) -> impl IntoElement {
    let (fg, bg) = (p.qr_foreground.to_hsla(), p.qr_background.to_hsla());
    canvas(
        |_, _, _| (),
        move |bounds: Bounds<gpui_kit::Pixels>, _, window, _| {
            window.paint_quad(fill(bounds, bg));
            let cells = (matrix.width + QR_QUIET_ZONE * 2) as f32;
            let cell = f32::from(bounds.size.width) / cells;
            for y in 0..matrix.width {
                for x in 0..matrix.width {
                    if matrix.is_dark(x, y) {
                        let origin = point(
                            bounds.origin.x + fixed_px((x + QR_QUIET_ZONE) as f32 * cell),
                            bounds.origin.y + fixed_px((y + QR_QUIET_ZONE) as f32 * cell),
                        );
                        window.paint_quad(fill(
                            Bounds::new(origin, size(fixed_px(cell + 0.25), fixed_px(cell + 0.25))),
                            fg,
                        ));
                    }
                }
            }
        },
    )
    .size(px(side))
    .flex_none()
}

// ---------------------------------------------------------------------------
// Evidence (device-setup-evidence.mjs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HttpsEvidence {
    #[default]
    Pending,
    Ok,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Evidence {
    pub traffic: bool,
    pub https: HttpsEvidence,
    pub metro: bool,
    pub count: usize,
}

fn started_ms(row: &StateRow) -> f64 {
    if row.started_at < 1e12 {
        row.started_at * 1000.0
    } else {
        row.started_at
    }
}

/// Never infer a particular emulator from shared loopback traffic or an ambiguous adb id.
pub fn device_evidence<R: std::borrow::Borrow<StateRow>>(
    rows: &[R],
    ids: &[String],
    addresses: &[String],
    platform: &str,
    since_ms: f64,
) -> Evidence {
    let matching: Vec<&StateRow> = rows
        .iter()
        .map(std::borrow::Borrow::borrow)
        .filter(|r| since_ms <= 0.0 || started_ms(r) >= since_ms)
        .filter(|r| {
            if !ids.is_empty() || !addresses.is_empty() {
                r.device_id.as_ref().is_some_and(|d| ids.contains(d))
                    || addresses.contains(&r.device)
            } else {
                r.client_is_local == Some(false)
                    && r.device_platform.as_deref().is_none_or(|p| p == platform)
            }
        })
        .collect();
    let latest = |list: &[&&StateRow]| {
        list.iter()
            .map(|r| started_ms(r))
            .fold(f64::NEG_INFINITY, f64::max)
    };
    let decrypted: Vec<&&StateRow> = matching
        .iter()
        .filter(|r| {
            r.ssl_inspected == Some(true)
                && r.kind != "tunnel"
                && r.is_encrypted != Some(true)
                && r.tls_failure.is_none()
                && r.status_code.is_some()
        })
        .collect();
    let failures: Vec<&&StateRow> = matching
        .iter()
        .filter(|r| r.tls_failure.is_some())
        .collect();
    let https = if !failures.is_empty() && latest(&failures) >= latest(&decrypted) {
        HttpsEvidence::Error
    } else if !decrypted.is_empty() {
        HttpsEvidence::Ok
    } else {
        HttpsEvidence::Pending
    };
    let metro = matching.iter().any(|r| {
        r.status_code == Some(200)
            && crate::state::parse_url(&r.url)
                .is_some_and(|u| u.port == Some(8081) && u.pathname.ends_with(".bundle"))
    });
    Evidence {
        traffic: !matching.is_empty(),
        https,
        metro,
        count: matching.len(),
    }
}

/// `androidRecordIds`.
pub fn android_record_ids(device: &AndroidDevice, sole_proxied_emulator: bool) -> Vec<String> {
    if device.kind == AndroidKind::Emulator {
        let mut ids = vec![
            format!("android-emulator:{}", device.serial),
            format!("android-emulator:{}", device.name),
            format!("android-device:{}", device.serial),
        ];
        if sole_proxied_emulator {
            ids.push("android-emulator:unknown".into());
        }
        ids
    } else {
        vec![format!("android-device:{}", device.serial)]
    }
}

/// "com.apple.CoreSimulator.SimRuntime.iOS-18-2" → "iOS 18.2"; iPad simulators read "iPadOS".
pub fn simulator_runtime_label(name: &str, runtime: &str) -> String {
    for family in ["iOS", "tvOS", "watchOS", "xrOS", "visionOS"] {
        if let Some(at) = runtime.find(&format!("{family}-")) {
            let version: String = runtime[at + family.len() + 1..]
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            let version = version.trim_end_matches('-');
            if version.is_empty() {
                break;
            }
            let family = if family == "iOS" && name.to_lowercase().contains("ipad") {
                "iPadOS"
            } else {
                family
            };
            return format!("{family} {}", version.replace('-', "."));
        }
    }
    runtime.to_string()
}

/// Step mark tone from an engine step status (`ok | pending | running | skipped | off | error`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepTone {
    Ok,
    Warn,
    Run,
    Idle,
}

pub fn step_tone(status: &str) -> StepTone {
    match status {
        "ok" => StepTone::Ok,
        "error" => StepTone::Warn,
        "running" => StepTone::Run,
        _ => StepTone::Idle,
    }
}

/// System Settings pane for setting the Mac proxy by hand: Wi-Fi when the active service is
/// Wi-Fi (Details… › Proxies lives there), otherwise Network.
pub fn manual_proxy_settings(service_name: Option<&str>) -> (&'static str, &'static str) {
    let wifi = service_name.is_none_or(|name| {
        let name = name.to_ascii_lowercase();
        name.contains("wi-fi") || name.contains("wifi") || name.contains("airport")
    });
    if wifi {
        (
            "Open Wi-Fi settings",
            "x-apple.systempreferences:com.apple.wifi-settings-extension",
        )
    } else {
        (
            "Open Network settings",
            "x-apple.systempreferences:com.apple.Network-Settings.extension",
        )
    }
}

/// The first sentence of `text`, with its full stop.
fn first_sentence(text: &str) -> String {
    match text.find(". ") {
        Some(end) => text[..=end].to_string(),
        None => text.to_string(),
    }
}

/// Whether a device-service reply means "the Mac proxy has to be set by hand": the simulator was
/// prepared without changing the proxy (`partial`), or its proxy step is `manual`.
pub fn reply_needs_manual_proxy(value: &Value) -> bool {
    value.get("partial").and_then(Value::as_bool) == Some(true)
        || value
            .pointer("/connection/proxy/status")
            .and_then(Value::as_str)
            == Some("manual")
}

fn android_connection(device: &AndroidDevice) -> Option<DeviceConnection> {
    device
        .connection
        .clone()
        .and_then(|v| serde_json::from_value(v).ok())
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Device listing (`devices_list`)
// ---------------------------------------------------------------------------

/// A listing with nothing in it: what the window shows before the engine answers.
pub fn empty_listing() -> DeviceListResponse {
    DeviceListResponse {
        simulator_notice: String::new(),
        simulators: Vec::new(),
        android: Vec::new(),
        network_services: Vec::new(),
        active_network_id: None,
        network_notice: String::new(),
        adb_available: false,
        simulator_tools_available: false,
        saved_proxy_targets: Vec::new(),
        certificate_path: std::path::PathBuf::new(),
        mac_certificate: None,
        proxy_port: 0,
        monitor_target: None,
        monitor_enabled: false,
        monitor_override: None,
        monitor_error: String::new(),
        monitor_needs_manual_proxy: false,
    }
}

/// Parse a `devices_list` reply. A bridge with no device service answers `null`; that is "nothing
/// listed yet" (`Ok(None)`), never an error banner.
pub fn parse_listing(value: Value) -> Result<Option<DeviceListResponse>, String> {
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Stable key of a setup page; drives the page-switch transition.
fn page_key(page: SetupPage) -> &'static str {
    match page {
        SetupPage::Mac => "mac",
        SetupPage::IosDevice => "ios-device",
        SetupPage::IosSimulator => "ios-simulator",
        SetupPage::AndroidDevice => "android-device",
        SetupPage::AndroidEmulator => "android-emulator",
    }
}

fn tone_color(tone: StepTone, p: &StreamglassPalette) -> Color {
    match tone {
        StepTone::Ok => p.q_ok,
        StepTone::Warn => p.q_warn,
        StepTone::Run => p.accent,
        StepTone::Idle => p.muted,
    }
}

/// A click handler that can be stored per segmented-control item.
type SegHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// `.ds-seg`: a bordered, pill-corner segmented control (`aria-pressed` item uses `--selection`).
fn segmented(
    id: &'static str,
    items: Vec<(SharedString, bool, SegHandler)>,
    p: &StreamglassPalette,
) -> Div {
    let count = items.len();
    let mut seg = div()
        .flex()
        .flex_none()
        .rounded(px(radii::SELECTED_ROW))
        .border_1()
        .border_color(p.line_strong.to_hsla())
        .overflow_hidden();
    for (index, (label, selected, handler)) in items.into_iter().enumerate() {
        seg = seg.child(
            div()
                .id(SharedString::from(format!("{id}-{label}")))
                .px(px(space::LG))
                // 5px: optical correction so the 12px label centres in a 26px segment.
                .py(px(5.0))
                .text_size(px(typography::BASE))
                .cursor_pointer()
                .when(index + 1 < count, |d| {
                    d.border_r_1().border_color(p.line.to_hsla())
                })
                .when(selected, |d| {
                    d.bg(p.selection.to_hsla()).text_color(p.text.to_hsla())
                })
                .when(!selected, |d| {
                    d.text_color(p.text_secondary.to_hsla())
                        .hover(|s| s.bg(p.hover.to_hsla()))
                })
                .child(label)
                .on_click(move |event, window, cx| handler(event, window, cx)),
        );
    }
    seg
}

/// A 1px `--line` rule above an element (stacked rows inside one bordered box).
fn rule_above<E: gpui_kit::Styled>(element: E, p: &StreamglassPalette) -> E {
    element.border_t_1().border_color(p.line.to_hsla())
}

/// `<summary>` row of a collapsible: chevron, semibold title and an optional right-aligned summary.
fn disclosure_row(
    id: &'static str,
    title: &'static str,
    summary: Option<SharedString>,
    open: bool,
    p: &StreamglassPalette,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(space::MD))
        .min_h(px(40.0))
        .px(px(space::LG))
        .py(px(space::MD))
        .cursor_pointer()
        .hover(|s| s.bg(p.hover.to_hsla()))
        .child(ui::icon(
            if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            },
            12.0,
            p.muted,
        ))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
        .child(div().flex_1())
        .children(summary.map(|s| {
            div()
                .text_size(px(11.0))
                .text_color(p.text_secondary.to_hsla())
                .text_right()
                .child(s)
        }))
}

/// `.ds-sec`: a bordered, rounded `<details>` box on `--input`.
fn section_box(summary: Stateful<Div>, body: Option<AnyElement>, p: &StreamglassPalette) -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(px(radii::CALLOUT))
        .border_1()
        .border_color(p.line.to_hsla())
        .bg(p.input.to_hsla())
        .overflow_hidden()
        .child(summary)
        .children(body)
}

/// Expanded body of a collapsible, faded in when it opens.
fn disclosure_body(id: &'static str, body: Div) -> AnyElement {
    crate::components::motion::fade_in(body, id, crate::theme::motion::DETAILS_MS)
        .into_any_element()
}

/// A QR code on a white 6px frame (`.ds-qrcol .qr-code`: 104px, 6px radius, hairline outline).
fn qr_card(matrix: QrMatrix, outer: f32, p: &StreamglassPalette) -> Div {
    div()
        .size(px(outer))
        .flex_none()
        .p(px(5.0))
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(p.line.to_hsla())
        .bg(p.qr_background.to_hsla())
        .overflow_hidden()
        .child(qr_element(matrix, outer - 12.0, p))
}

/// What the window is doing while a device-service call runs (shown under the tabs).
pub fn busy_label(key: &str) -> &'static str {
    match key {
        "mac-enable-proxy" => "Turning on Mac capture…",
        "mac-restore-proxy" => "Restoring the saved proxy settings…",
        "mac-trust-ca" => "Trusting the certificate… macOS may ask for permission.",
        "lan-on" => "Turning on local network access…",
        "site" | "inventory" => "Starting the setup page…",
        "pair" => "Starting wireless pairing…",
        "pair-cancel" => "Cancelling pairing…",
        "revert-all" => "Reverting proxies set by Streamglass…",
        "connect-all" => "Connecting devices…",
        "options" => "Saving options…",
        k if k.starts_with("sim-") || k.starts_with("android-") => "Working with the device…",
        _ => "Working…",
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

pub struct ConnectDeviceWindow {
    page: SetupPage,
    inventory: Option<DeviceInventory>,
    listing: Option<DeviceListResponse>,
    busy: Option<String>,
    notice: String,
    error: String,
    network: Option<String>,
    opened_ms: f64,
    pairing_qr: Option<String>,
    phone: Option<String>,
    show_dev_shortcuts: bool,
    show_network: bool,
    show_mac_help: bool,
    show_options: bool,
    show_help: bool,
    /// Show the "set the proxy manually" panel (Mac and iOS Simulator pages).
    show_manual_proxy: bool,
    /// The panel opened because this account may not change the proxy (wording only).
    manual_proxy_denied: bool,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ConnectDeviceWindow {
    pub fn new(
        initial_page: Option<SetupPage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::components::motion::track_window_activity(window, cx);
        let store = crate::store(cx);
        let store_sub = cx.observe(&store, |this: &mut Self, store, cx| {
            if let Some(inv) = store.read(cx).device_inventory.clone() {
                this.inventory = Some(inv);
            }
            cx.notify();
        });
        let release = cx.on_release(|_, cx| {
            let bridge = crate::bridge(cx);
            cx.background_executor()
                .spawn(async move {
                    let _ = bridge.devices_watch(false);
                })
                .detach();
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let this = Self {
            page: initial_page.unwrap_or(SetupPage::Mac),
            inventory: store.read(cx).device_inventory.clone(),
            listing: None,
            busy: None,
            notice: String::new(),
            error: String::new(),
            network: None,
            opened_ms: now_ms(),
            pairing_qr: None,
            phone: None,
            show_dev_shortcuts: false,
            show_network: false,
            show_mac_help: false,
            show_options: false,
            show_help: false,
            show_manual_proxy: false,
            manual_proxy_denied: false,
            focus,
            _subscriptions: vec![store_sub, release],
        };
        ui::spawn_bridge(
            cx,
            |b| b.devices_watch(true).and_then(|_| b.devices_inventory()),
            |this: &mut Self, r, _| match r {
                Ok(inv) => this.inventory = Some(inv),
                Err(e) => this.error = e,
            },
        );
        this.refresh_listing(cx);
        crate::set_focused_menu_role(MenuWindowRole::Editor, cx);
        this
    }

    pub fn set_page(&mut self, page: SetupPage, cx: &mut Context<Self>) {
        self.page = page;
        self.notice.clear();
        self.error.clear();
        self.show_manual_proxy = false;
        self.manual_proxy_denied = false;
        cx.notify();
    }

    fn apply_listing(&mut self, listing: DeviceListResponse, cx: &mut Context<Self>) {
        let enabled = listing.monitor_enabled;
        self.listing = Some(listing);
        let store = crate::store(cx);
        store.update(cx, |s, cx| {
            if s.mac_capture_enabled != enabled {
                s.mac_capture_enabled = enabled;
                cx.notify();
            }
        });
    }

    fn refresh_listing(&self, cx: &mut Context<Self>) {
        ui::spawn_bridge(
            cx,
            |b| b.devices_list(json!({})),
            |this: &mut Self, r, cx| match r.and_then(parse_listing) {
                Ok(Some(listing)) => this.apply_listing(listing, cx),
                // `null`: the bridge has nothing to list. Show an empty listing and leave the shared
                // capture state alone instead of surfacing a deserialization error.
                Ok(None) => {
                    if this.listing.is_none() {
                        this.listing = Some(empty_listing());
                    }
                }
                Err(e) => this.error = e,
            },
        );
    }

    /// Run a device-service call; folds `inventory`, `devices` and `message` from the result.
    fn run(
        &mut self,
        key: impl Into<String>,
        op: impl FnOnce(&dyn UiBackendBridge) -> BridgeResult<Value> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.busy = Some(key.into());
        self.error.clear();
        self.notice.clear();
        cx.notify();
        ui::spawn_bridge_typed(cx, op, |this: &mut Self, result, cx| {
            this.busy = None;
            match result {
                Ok(value) => {
                    let manual = reply_needs_manual_proxy(&value);
                    if manual {
                        this.show_manual_proxy = true;
                        this.manual_proxy_denied = true;
                    }
                    if let Some(inv) = value
                        .get("inventory")
                        .cloned()
                        .and_then(|v| serde_json::from_value(v).ok())
                    {
                        this.inventory = Some(inv);
                    }
                    if let Some(listing) = value
                        .get("devices")
                        .cloned()
                        .and_then(|v| serde_json::from_value::<DeviceListResponse>(v).ok())
                    {
                        this.apply_listing(listing, cx);
                    }
                    if let Some(message) = value
                        .get("message")
                        .and_then(Value::as_str)
                        .filter(|m| !m.is_empty())
                    {
                        if value.get("ok").and_then(Value::as_bool) == Some(false) {
                            this.error = message.to_string();
                        } else if manual {
                            // The panel carries the proxy steps; keep only what was done.
                            this.notice = first_sentence(message);
                        } else {
                            this.notice = message.to_string();
                        }
                    }
                    if let Some(qr) = value.get("qrText").and_then(Value::as_str) {
                        this.pairing_qr = Some(qr.to_string());
                    }
                }
                // Device actions report a missing permission (no admin rights, or the macOS
                // prompt was declined) as `Denied`. That is not an error for the user: offer the
                // manual proxy steps instead of a red banner.
                Err(BridgeError::Denied(_)) => {
                    this.show_manual_proxy = true;
                    this.manual_proxy_denied = true;
                }
                Err(e) => this.error = e.to_string(),
            }
            this.refresh_listing(cx);
        });
    }

    fn device_action(&mut self, action: &'static str, cx: &mut Context<Self>) {
        let network = self.network.clone();
        self.run(
            action,
            move |b| {
                b.devices_action(
                    json!({ "action": action, "target": network, "networkTarget": network }),
                )
            },
            cx,
        );
    }

    fn is_busy(&self, key: &str) -> bool {
        self.busy.as_deref() == Some(key)
    }

    // --- shared bits -------------------------------------------------------------

    /// `.ds-dot`: a round status dot.
    fn dot(color: Color, size: f32) -> Div {
        div()
            .size(px(size))
            .rounded_full()
            .flex_none()
            .bg(color.to_hsla())
    }

    /// `.ds-mac-row`: title (+ secondary line) on the left, actions or status on the right.
    fn mac_row(
        label: &'static str,
        secondary: Option<AnyElement>,
        right: impl IntoElement,
        p: &StreamglassPalette,
    ) -> Div {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(space::MD))
            .min_h(px(48.0))
            .px(px(space::LG))
            .py(px(space::MD))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                    .children(secondary.map(|s| {
                        div()
                            .text_size(px(11.0))
                            .text_color(p.text_secondary.to_hsla())
                            .child(s)
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap(px(8.0))
                    .child(right),
            )
    }

    fn step_mark(tone: StepTone, number: usize, p: &StreamglassPalette) -> Div {
        let (glyph, color) = match tone {
            StepTone::Ok => ("✓".to_string(), p.q_ok),
            StepTone::Warn => ("!".to_string(), p.q_warn),
            StepTone::Run => ("…".to_string(), p.accent),
            StepTone::Idle => (number.to_string(), p.muted),
        };
        div()
            .size(px(18.0))
            .flex_none()
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.0))
            .font_weight(FontWeight::BOLD)
            .border_1()
            .border_color(color.to_hsla())
            .text_color(color.to_hsla())
            .bg(color.mix(p.bg, 12.0).to_hsla())
            .child(SharedString::from(glyph))
    }

    fn step(
        number: usize,
        tone: StepTone,
        title: &str,
        body: impl IntoElement,
        p: &StreamglassPalette,
    ) -> Div {
        div()
            .flex()
            .gap(px(space::LG))
            .items_start()
            .py(px(space::LG))
            .child(Self::step_mark(tone, number, p))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(ui::strong(title.to_string()))
                    .child(body),
            )
    }

    /// `.ds-pill`: neutral text on `--raised` with a 7px status dot.
    fn pill(label: &str, tone: StepTone, p: &StreamglassPalette) -> Div {
        let dot = if tone == StepTone::Idle {
            p.line_strong
        } else {
            tone_color(tone, p)
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(space::SM))
            .px(px(space::MD))
            .py(px(3.0))
            .rounded(px(radii::BUTTON))
            .border_1()
            .border_color(p.line.to_hsla())
            .bg(p.raised.to_hsla())
            .text_size(px(11.0))
            .text_color(p.text_secondary.to_hsla())
            .child(Self::dot(dot, 7.0))
            .child(SharedString::from(label.to_string()))
    }

    fn copy_button(id: &str, label: &str, text: String) -> Button {
        let label_owned = label.to_string();
        // "Copy IP:port" -> "Copied IP:port" so the toast says what landed on the clipboard.
        let toast = format!("Copied {}", label.trim_start_matches("Copy "));
        Button::new(SharedString::from(id.to_string()))
            .label(label_owned)
            .small()
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                ui::copy_text(text.clone(), cx);
                let store = crate::store(cx);
                store.update(cx, |s, cx| {
                    s.push_toast(crate::bridge::Toast::new(toast.clone()), None);
                    cx.notify();
                });
            })
    }

    /// A mono value that copies itself on click (address, endpoint): hover tint + tooltip.
    fn copyable_code(
        id: impl Into<SharedString>,
        text: String,
        p: &StreamglassPalette,
        cx: &App,
    ) -> Stateful<Div> {
        let value = text.clone();
        div()
            .id(id.into())
            .cursor_pointer()
            .rounded(px(radii::BADGE))
            .hover(|s| s.bg(p.hover.to_hsla()))
            .tooltip_text("Click to copy")
            .child(ui::code(text, p, cx))
            .on_click(move |_, _, cx| ui::copy_with_toast(value.clone(), "Copied address", cx))
    }

    fn open_tls_settings(cx: &mut App) {
        crate::request_route(
            UtilityWindowRoute::Settings {
                section: Some(SettingsSection::Tls),
            },
            cx,
        );
    }

    // --- This Mac ----------------------------------------------------------------

    /// Manual Mac proxy steps with a button that opens System Settings. Shown instead of an error
    /// when this account may not change the proxy, or on request from the Mac page.
    fn render_manual_proxy(&self, denied: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let port = crate::store(cx)
            .read(cx)
            .snapshot
            .settings
            .settings
            .proxy_port;
        let endpoint = format!("127.0.0.1:{port}");
        let service = self.listing.as_ref().and_then(|l| {
            let id = self.network.as_ref().or(l.active_network_id.as_ref())?;
            l.network_services
                .iter()
                .find(|s| &s.id == id)
                .map(|s| s.name.clone())
        });
        let (open_label, open_url) = manual_proxy_settings(service.as_deref());
        let lead = if denied {
            "This Mac account can’t change the proxy automatically, so set it yourself."
        } else {
            "Set the Mac proxy yourself if Streamglass can’t change it for you."
        };
        let steps = [
            "Open Wi-Fi settings, then click Details… next to the network you’re using (for a wired connection, open Network and choose the service).".to_string(),
            "Choose Proxies.".to_string(),
            format!("Turn on Web proxy (HTTP) and Secure web proxy (HTTPS). For both, set the server to 127.0.0.1 and the port to {port}."),
            "Click OK. If these settings are locked, ask Tech Support to set the proxy.".to_string(),
        ];
        let mut list = div().flex().flex_col().gap(px(space::XS));
        for (index, step) in steps.into_iter().enumerate() {
            list = list.child(
                div()
                    .flex()
                    .gap(px(space::SM))
                    .child(
                        div()
                            .flex_none()
                            .w(px(space::XL))
                            .child(SharedString::from(format!("{}.", index + 1))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(SharedString::from(step)),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .px(px(space::LG))
            .py(px(space::LG))
            .rounded(px(radii::CALLOUT))
            .border_1()
            .border_color(p.line.to_hsla())
            .bg(p.selection.to_hsla())
            .text_size(px(11.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(ui::icon(IconName::Info, 13.0, p.accent))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Set the proxy manually"),
                    ),
            )
            .child(div().text_color(p.text_secondary.to_hsla()).child(lead))
            .child(list.text_color(p.text_secondary.to_hsla()))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(space::SM))
                    .child(
                        Button::new("manual-proxy-open")
                            .primary()
                            .small()
                            .label(open_label)
                            .cursor_pointer()
                            .on_click(move |_, _, cx| cx.open_url(open_url)),
                    )
                    .child(Self::copy_button(
                        "manual-proxy-ip",
                        "Copy IP",
                        "127.0.0.1".into(),
                    ))
                    .child(Self::copy_button(
                        "manual-proxy-port",
                        "Copy port",
                        port.to_string(),
                    ))
                    .child(Self::copy_button(
                        "manual-proxy-ipport",
                        "Copy IP:port",
                        endpoint,
                    )),
            )
            .into_any_element()
    }

    fn render_mac(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let (proxy_running, port, rows_since) = {
            let s = crate::store(cx).read(cx);
            let since = self.opened_ms;
            let count = s
                .snapshot
                .records
                .iter()
                .filter(|r| r.client_is_local == Some(true) && started_ms(r) >= since)
                .count();
            (
                s.snapshot.settings.proxy_running,
                s.snapshot.settings.settings.proxy_port,
                count,
            )
        };
        let listing = self.listing.clone();
        let monitor = listing.as_ref().is_some_and(|l| l.monitor_enabled);
        // A permission failure from the background monitor shows the manual proxy panel (see
        // `render`) instead of an error.
        let monitor_error = listing
            .as_ref()
            .filter(|l| !l.monitor_needs_manual_proxy)
            .map(|l| l.monitor_error.clone())
            .unwrap_or_default();
        let cert = listing.as_ref().and_then(|l| l.mac_certificate.clone());
        let cert_text = match &cert {
            Some(c) if c.installed && c.trusted != Some(false) => "Installed and trusted",
            Some(c) if c.installed => "Installed but not trusted",
            Some(_) => "CA certificate missing",
            None => "Checking certificate…",
        };
        let trusted = cert
            .as_ref()
            .is_some_and(|c| c.installed && c.trusted != Some(false));
        let endpoint = format!("127.0.0.1:{port}");
        let busy = self.busy.is_some();
        let line = p.line.to_hsla();

        // Mac capture: `● 127.0.0.1:9090 · Monitor on` + Enable / Disable capture.
        let capture_status = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(Self::dot(
                if monitor && proxy_running {
                    p.q_ok
                } else {
                    p.muted
                },
                6.0,
            ))
            .child(Self::copyable_code(
                "mac-endpoint",
                endpoint.clone(),
                &p,
                cx,
            ))
            .child(div().child(if monitor {
                "· Monitor on"
            } else {
                "· Monitor off"
            }))
            .when(!proxy_running, |d| {
                d.child(ui::chip("Listener stopped", p.q_warn, &p))
            })
            .into_any_element();
        let capture_actions =
            div()
                .flex()
                .gap(px(8.0))
                .when(!monitor, |d| {
                    d.child(
                        Button::new("mac-enable")
                            .primary()
                            .px(px(12.0))
                            .label(if self.is_busy("mac-enable-proxy") {
                                "Enabling…"
                            } else {
                                "Enable capture"
                            })
                            .disabled(busy)
                            .when(!busy, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.device_action("mac-enable-proxy", cx)
                            })),
                    )
                })
                .when(monitor, |d| {
                    d.child(
                        Button::new("mac-disable")
                            .px(px(12.0))
                            .label(if self.is_busy("mac-restore-proxy") {
                                "Disabling…"
                            } else {
                                "Disable capture"
                            })
                            .disabled(busy)
                            .when(!busy, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.device_action("mac-restore-proxy", cx)
                            })),
                    )
                });

        // `.ds-mac-info`: full-width note on `--selection`.
        let info = div()
            .flex()
            .items_start()
            .gap(px(space::MD))
            .px(px(space::LG))
            .py(px(space::MD))
            .bg(p.selection.to_hsla())
            .text_size(px(11.0))
            .child(div().pt(px(1.0)).flex_none().child(ui::icon(IconName::Info, 13.0, p.accent)))
            .child(div().flex_1().min_w(px(0.0)).child("Mac capture may need administrator access. Ask Tech Support to enable it if you don’t have access."))
            .when(!self.show_manual_proxy, |d| {
                d.child(
                    Button::new("mac-manual-proxy")
                        .small()
                        .ghost()
                        .flex_none()
                        .label("Set up manually")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_manual_proxy = true;
                            cx.notify();
                        })),
                )
            });

        // Traffic: status on the right, hint under the title while waiting.
        let (traffic, traffic_hint) = if rows_since > 0 {
            (
                format!("{rows_since} requests recorded since opening setup"),
                None,
            )
        } else if monitor {
            (
                "Waiting for traffic".to_string(),
                Some("Open an app or page on this Mac."),
            )
        } else {
            ("None recorded".to_string(), None)
        };
        let traffic_status = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(11.0))
            .text_color(p.text_secondary.to_hsla())
            .child(Self::dot(
                if rows_since > 0 { p.q_ok } else { p.muted },
                6.0,
            ))
            .child(SharedString::from(traffic));

        // HTTPS inspection.
        let https_status = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(Self::dot(if trusted { p.q_ok } else { p.muted }, 6.0))
            .child(cert_text)
            .into_any_element();
        let https_actions = div()
            .flex()
            .flex_wrap()
            .gap(px(8.0))
            .child(
                Button::new("mac-trust")
                    .px(px(12.0))
                    .label(if cert.as_ref().is_some_and(|c| c.installed) {
                        "Trust certificate"
                    } else {
                        "Install and trust"
                    })
                    .disabled(busy)
                    .when(!busy, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _, _, cx| this.device_action("mac-trust-ca", cx))),
            )
            .child(
                Button::new("mac-tls")
                    .px(px(12.0))
                    .label("TLS allowlist")
                    .tooltip("Choose which domains are decrypted (Settings › HTTPS / TLS)")
                    .cursor_pointer()
                    .on_click(|_, _, cx| Self::open_tls_settings(cx)),
            );

        // Network: collapsed row with the active service on the right.
        let services = listing
            .as_ref()
            .map(|l| l.network_services.clone())
            .unwrap_or_default();
        let active_id = listing.as_ref().and_then(|l| l.active_network_id.clone());
        let selected_id = self.network.clone().or(active_id);
        let network_name = selected_id
            .as_ref()
            .and_then(|id| services.iter().find(|s| &s.id == id))
            .map(|s| s.name.clone());
        let network_summary = match (&network_name, self.network.is_none()) {
            (Some(name), true) => format!("{name} · Automatic"),
            (Some(name), false) => name.clone(),
            (None, _) => "Automatic".to_string(),
        };
        let mut networks = div().flex().flex_wrap().gap(px(4.0)).child(
            Button::new("net-auto")
                .small()
                .label("Automatic active network")
                .selected(self.network.is_none())
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.network = None;
                    cx.notify();
                })),
        );
        for service in services {
            let id = service.id.clone();
            let label = match &service.interface {
                Some(i) => format!(
                    "{} ({i}){}",
                    service.name,
                    if service.active { " · active" } else { "" }
                ),
                None => service.name.clone(),
            };
            networks = networks.child(
                Button::new(SharedString::from(format!("net-{}", service.id)))
                    .small()
                    .label(label)
                    .selected(self.network.as_deref() == Some(id.as_str()))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.network = Some(id.clone());
                        cx.notify();
                    })),
            );
        }
        let network_notice = listing
            .as_ref()
            .map(|l| l.network_notice.clone())
            .unwrap_or_default();
        let net_apply_disabled = busy || !monitor;
        let network_body = self.show_network.then(|| {
            disclosure_body(
                "mac-network-body",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .pl(px(32.0))
                    .pr(px(12.0))
                    .pb(px(12.0))
                    .child(ui::muted(
                        if network_notice.is_empty() {
                            "Detecting the active network…".to_string()
                        } else {
                            network_notice.clone()
                        },
                        &p,
                    ))
                    .child(ui::field("Network service", networks, &p))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(
                                Button::new("net-apply")
                                    .small()
                                    .label("Apply network")
                                    .disabled(net_apply_disabled)
                                    .when(!net_apply_disabled, |b| b.cursor_pointer())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.device_action("mac-enable-proxy", cx)
                                    })),
                            )
                            .child(
                                Button::new("net-refresh")
                                    .small()
                                    .label("Refresh networks")
                                    .cursor_pointer()
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.refresh_listing(cx)),
                                    ),
                            ),
                    ),
            )
        });
        let network_row = disclosure_row(
            "mac-network",
            "Network",
            Some(SharedString::from(network_summary)),
            self.show_network,
            &p,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_network = !this.show_network;
            cx.notify();
        }));

        // Troubleshooting: collapsed by default.
        let tips = [
            "Enable capture and open an app that uses the Mac system proxy.",
            "For HTTPS bodies, trust the certificate and add the domain to the TLS allowlist. Then reload.",
            "With a VPN, choose the active service in Network.",
            "Disable capture restores saved proxy settings. Use macOS System Settings to manage a proxy set elsewhere.",
            "Set the proxy manually: System Settings › Network › Wi-Fi › Details › Proxies. Turn on Web proxy (HTTP) and Secure web proxy (HTTPS) with the proxy address below, then click OK.",
            "Still no traffic after changing networks: turn Wi-Fi off and on, or forget the network and join it again, then enable capture again.",
        ];
        let help_body = self.show_mac_help.then(|| {
            let mut body = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .pl(px(32.0))
                .pr(px(12.0))
                .pb(px(12.0))
                .text_color(p.text_secondary.to_hsla());
            for tip in tips {
                body = body.child(
                    div()
                        .flex()
                        .gap(px(6.0))
                        .child(div().flex_none().child("•"))
                        .child(div().flex_1().min_w(px(0.0)).child(tip)),
                );
            }
            body = body.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.0))
                    .pt(px(4.0))
                    .child(ui::muted("Proxy address", &p))
                    .child(Self::copy_button("copy-ip", "Copy IP", "127.0.0.1".into()))
                    .child(Self::copy_button(
                        "copy-port",
                        "Copy port",
                        port.to_string(),
                    ))
                    .child(Self::copy_button(
                        "copy-ipport",
                        "Copy IP:port",
                        endpoint.clone(),
                    )),
            );
            disclosure_body("mac-help-body", body)
        });
        let help_row = disclosure_row("mac-help", "Troubleshooting", None, self.show_mac_help, &p)
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_mac_help = !this.show_mac_help;
                cx.notify();
            }));

        div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .rounded(px(radii::CALLOUT))
                    .border_1()
                    .border_color(line)
                    .overflow_hidden()
                    .child(Self::mac_row(
                        "Mac capture",
                        Some(capture_status),
                        capture_actions,
                        &p,
                    ))
                    .child(rule_above(info, &p))
                    .child(rule_above(
                        Self::mac_row(
                            "Traffic",
                            traffic_hint.map(|h| div().child(h).into_any_element()),
                            traffic_status,
                            &p,
                        ),
                        &p,
                    ))
                    .child(rule_above(
                        Self::mac_row("HTTPS inspection", Some(https_status), https_actions, &p),
                        &p,
                    ))
                    .child(rule_above(network_row, &p))
                    .children(network_body)
                    .child(rule_above(help_row, &p))
                    .children(help_body),
            )
            .when(!monitor_error.is_empty(), |d| {
                d.child(ui::error_text(monitor_error, &p))
            })
            .into_any_element()
    }

    // --- Real device ---------------------------------------------------------------

    /// `.ds-proxy-endpoint > span`: `Proxy host <code>` on a raised, bordered chip. Click copies
    /// the value (the phone's proxy form needs host and port typed in by hand).
    fn endpoint_pill(
        id: &'static str,
        label: &'static str,
        value: String,
        p: &StreamglassPalette,
        cx: &App,
    ) -> Stateful<Div> {
        let copied = value.clone();
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_baseline()
            .gap(px(space::MD))
            .px(px(space::MD))
            .py(px(space::XS))
            .rounded(px(radii::BUTTON))
            .border_1()
            .border_color(p.line_strong.to_hsla())
            .bg(p.raised.to_hsla())
            .text_size(px(11.0))
            .text_color(p.text_secondary.to_hsla())
            .cursor_pointer()
            .hover(|s| s.bg(p.hover.to_hsla()))
            .tooltip_text(format!("Copy proxy {}", label.trim_start_matches("Proxy ")))
            .on_click(move |_, _, cx| ui::copy_with_toast(copied.clone(), "Copied proxy value", cx))
            .child(label)
            .child(
                div()
                    .font_family(ui::mono(cx))
                    .text_size(px(14.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.text.to_hsla())
                    .child(SharedString::from(value)),
            )
    }

    fn render_real(&mut self, android: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let platform = if android { "android" } else { "ios" };
        let lan = self.inventory.as_ref().map(|i| i.lan.clone());
        let lan_on = lan.as_ref().is_some_and(|l| l.enabled);
        let lan_address = lan.as_ref().and_then(|l| l.address.clone());
        let host = lan_address.clone().unwrap_or_else(|| "Unavailable".into());
        let port = lan.as_ref().map(|l| l.proxy_port).unwrap_or_default();
        let setup_url = lan.as_ref().and_then(|l| l.setup_url.clone());
        let (rows, lan_requests, names) = {
            let s = crate::store(cx).read(cx);
            (
                s.snapshot.records.clone(),
                s.snapshot.lan_requests.clone(),
                s.device_names.clone(),
            )
        };

        let mut phones: Vec<String> = rows
            .iter()
            .filter(|r| {
                r.client_is_local == Some(false)
                    && r.device_platform.as_deref().is_none_or(|d| d == platform)
            })
            .map(|r| r.device.clone())
            .collect();
        phones.sort();
        phones.dedup();
        let addresses: Vec<String> = self.phone.iter().cloned().collect();
        let evidence = device_evidence(&rows, &[], &addresses, platform, self.opened_ms);

        let busy = self.busy.is_some();
        // `.ds-lan`: Wi-Fi glyph + endpoint pills (or the "off" note) on `--input`.
        let lan_bar = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(space::LG))
            .px(px(space::LG))
            .py(px(space::MD))
            .rounded(px(radii::CALLOUT))
            .border_1()
            .border_color(p.line.to_hsla())
            .bg(p.input.to_hsla())
            .text_color(p.text_secondary.to_hsla())
            .child(ui::icon(IconName::Wifi, 18.0, p.text_secondary))
            .when(lan_on, |d| {
                d.child(Self::endpoint_pill(
                    "pill-host",
                    "Proxy host",
                    host.clone(),
                    &p,
                    cx,
                ))
                .child(Self::endpoint_pill(
                    "pill-port",
                    "Proxy port",
                    port.to_string(),
                    &p,
                    cx,
                ))
                    .child(div().flex_1())
                    .child(ui::chip("Local network access on", p.q_ok, &p))
            })
            .when(!lan_on, |d| {
                d.child(div().flex_1().min_w(px(0.0)).child(SharedString::from(match &lan_address {
                    Some(ip) => format!("Real devices reach Streamglass over Wi-Fi. Local network access is off. This Mac: {ip}"),
                    None => "Real devices reach Streamglass over Wi-Fi. Local network access is off. Join the same Wi-Fi network as the phone to get a LAN address.".to_string(),
                })))
                .child(
                    Button::new("lan-on").primary().small().label("Turn on").disabled(busy).when(!busy, |b| b.cursor_pointer()).on_click(cx.listener(|this, _, _, cx| {
                        this.run(
                            "lan-on",
                            |b| {
                                b.settings_update(SettingsUpdate { listen_host: Some("0.0.0.0".into()), ..SettingsUpdate::default() })?;
                                Ok(json!({ "message": "Local network access is on." }))
                            },
                            cx,
                        );
                    })),
                )
            });

        // `.ds-qrcol`: 128px column with a 104px QR and a centred caption.
        let qr_column = div()
            .w(px(144.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .items_center()
            .children(
                setup_url
                    .clone()
                    .and_then(|url| qr_matrix(&url))
                    .map(|m| qr_card(m, 128.0, &p)),
            )
            .when(setup_url.is_none(), |d| {
                d.child(div().w_full().text_center().child(ui::muted(
                    "The phone setup page appears when local network access is on.",
                    &p,
                )))
                .when(lan_on, |d| {
                    d.child(
                        Button::new("site-start")
                            .label("Start setup page")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run(
                                    "site",
                                    |b| {
                                        b.devices_setup_site(json!({ "enabled": true }))
                                            .map(|_| json!({}))
                                    },
                                    cx,
                                );
                                this.run(
                                    "inventory",
                                    |b| {
                                        b.devices_inventory().map(|inv| json!({ "inventory": inv }))
                                    },
                                    cx,
                                );
                            })),
                    )
                })
            })
            .when_some(setup_url.clone(), |d, url| {
                d.child(
                    div()
                        .w_full()
                        .text_center()
                        .text_size(px(10.0))
                        .text_color(p.muted.to_hsla())
                        .child("Scan with the phone camera"),
                )
                .child(Self::copy_button("copy-url", "Copy URL", url.clone()))
                .child(
                    Button::new("open-site")
                        .small()
                        .ghost()
                        .label("Open setup page")
                        .cursor_pointer()
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
            });

        let wifi_instruction = if android {
            "Settings › Network & internet › Wi-Fi › (your network) › Edit › Proxy: Manual"
        } else {
            "Settings › Wi-Fi › ⓘ › Configure Proxy › Manual"
        };
        let mut has_waiting = false;
        let mut approvals = div().flex().flex_col().gap(px(space::XS));
        for req in lan_requests
            .iter()
            .filter(|r| !r.denied || addresses.is_empty() || addresses.contains(&r.address))
        {
            if !req.denied {
                has_waiting = true;
            }
            let (allow, deny) = (req.address.clone(), req.address.clone());
            let name = names.get(&req.address).cloned();
            approvals = approvals.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .child(Self::copyable_code(
                        SharedString::from(format!("lan-addr-{}", req.address)),
                        req.address.clone(),
                        &p,
                        cx,
                    ))
                    .children(name.map(|n| ui::muted(n, &p)))
                    .when(req.denied, |d| d.child(ui::muted("was refused", &p)))
                    .child(
                        Button::new(SharedString::from(format!("lan-allow-{}", req.address)))
                            .small()
                            .primary()
                            .label(if req.denied { "Allow" } else { "Allow device" })
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                super::settings_window::lan_decide(allow.clone(), true, cx)
                            }),
                    )
                    .when(!req.denied, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("lan-deny-{}", req.address)))
                                .small()
                                .label("Deny")
                                .cursor_pointer()
                                .on_click(move |_, _, cx| {
                                    super::settings_window::lan_decide(deny.clone(), false, cx)
                                }),
                        )
                    }),
            );
        }
        if lan_on && !has_waiting && self.phone.is_none() {
            approvals = approvals.child(ui::muted(
                "Waiting for new traffic. Open an app on the phone to verify the proxy.",
                &p,
            ));
        }
        let traffic_tone = if evidence.traffic {
            StepTone::Ok
        } else {
            StepTone::Idle
        };
        let https_tone = match evidence.https {
            HttpsEvidence::Ok => StepTone::Ok,
            HttpsEvidence::Error => StepTone::Warn,
            HttpsEvidence::Pending => StepTone::Idle,
        };
        let metro_running = self.inventory.as_ref().is_some_and(|i| i.metro.running);
        let filter_device = self.phone.clone().or_else(|| phones.first().cloned());
        let address = format!("{host}:{port}");
        let mut steps: Vec<Div> = vec![
            Self::step(
                1,
                if lan_on && evidence.traffic {
                    StepTone::Ok
                } else {
                    StepTone::Idle
                },
                "Set the Wi-Fi proxy",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(ui::muted(wifi_instruction, &p))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .child(Self::copyable_code("step-address", address.clone(), &p, cx))
                            .child(Self::copy_button("copy-addr", "Copy address", address)),
                    )
                    .child(approvals),
                &p,
            ),
            Self::step(
                2,
                https_tone,
                "Install the certificate",
                ui::muted(
                    if android {
                        "Open the setup page on the phone, download the certificate, then Settings › Security › Encryption & credentials › Install a certificate › CA certificate."
                    } else {
                        "Open the setup page in Safari, allow the profile, install it in Settings › General › VPN & Device Management, then enable full trust in Settings › General › About › Certificate Trust Settings."
                    },
                    &p,
                ),
                &p,
            ),
            Self::step(
                3,
                https_tone,
                if evidence.https == HttpsEvidence::Error {
                    "TLS handshake failed"
                } else {
                    "Verify HTTPS"
                },
                ui::muted(
                    match evidence.https {
                        HttpsEvidence::Ok => "HTTPS traffic from the phone is being inspected.",
                        HttpsEvidence::Error => {
                            "The phone refused the Streamglass certificate. Check that it is installed and trusted, and that the host is in the TLS allowlist."
                        }
                        HttpsEvidence::Pending => {
                            "Open an app that uses an allowlisted HTTPS host."
                        }
                    },
                    &p,
                ),
                &p,
            ),
        ];
        if metro_running {
            steps.push(Self::step(
                4,
                if evidence.metro {
                    StepTone::Ok
                } else {
                    StepTone::Idle
                },
                "Metro over Wi-Fi",
                ui::muted(format!("Point the app's bundler host at {host}:8081."), &p),
                &p,
            ));
        }
        steps.push(Self::step(
            if metro_running { 5 } else { 4 },
            traffic_tone,
            "Traffic",
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(ui::muted(
                    if evidence.traffic {
                        format!("{} requests from the phone", evidence.count)
                    } else {
                        "Waiting for traffic".into()
                    },
                    &p,
                ))
                .when_some(filter_device, |d, device| {
                    d.child(
                        Button::new("filter-phone")
                            .small()
                            .label("Filter captures")
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                let device = device.clone();
                                let store = crate::store(cx);
                                store.update(cx, |s, cx| {
                                    s.filters.device = Some(device);
                                    cx.emit(crate::state::StoreEvent::Changed);
                                    cx.notify();
                                });
                            }),
                    )
                }),
            &p,
        ));
        // Progress: how many steps the live captures have verified so far. Steps 2 and 3 both
        // wait on HTTPS evidence (the certificate itself can't be observed from the Mac).
        let total_steps = steps.len();
        let verified_steps = usize::from(lan_on && evidence.traffic)
            + if https_tone == StepTone::Ok { 2 } else { 0 }
            + usize::from(metro_running && evidence.metro)
            + usize::from(evidence.traffic);
        let all_verified = verified_steps >= total_steps;
        let progress = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(space::MD))
            .py(px(space::MD))
            .border_b_1()
            .border_color(p.line_subtle.to_hsla())
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.text_secondary.to_hsla())
                    .child("Setup checklist"),
            )
            .child(if all_verified {
                ui::chip("All set", p.q_ok, &p)
            } else {
                ui::muted(
                    format!("{verified_steps} of {total_steps} verified by live traffic"),
                    &p,
                )
            });
        // `.ds-guide`: steps separated by hairlines inside one bordered panel.
        let last = steps.len().saturating_sub(1);
        let mut guide = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(280.0))
            .px(px(space::XL))
            .py(px(space::XS))
            .rounded(px(radii::CALLOUT))
            .border_1()
            .border_color(p.line_strong.to_hsla())
            .bg(p.input.to_hsla())
            .child(progress);
        for (index, step) in steps.into_iter().enumerate() {
            guide = guide.child(if index < last {
                step.border_b_1().border_color(p.line_subtle.to_hsla())
            } else {
                step
            });
        }

        let mut col = div().flex().flex_col().gap(px(space::LG)).child(lan_bar);
        if phones.len() > 1 {
            let mut picker = div().flex().flex_wrap().gap(px(space::XS)).child(
                Button::new("phone-any")
                    .small()
                    .label("Any phone")
                    .selected(self.phone.is_none())
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.phone = None;
                        cx.notify();
                    })),
            );
            for phone in phones {
                let id = phone.clone();
                let label = names.get(&phone).cloned().unwrap_or_else(|| phone.clone());
                picker = picker.child(
                    Button::new(SharedString::from(format!("phone-{phone}")))
                        .small()
                        .label(label)
                        .selected(self.phone.as_deref() == Some(phone.as_str()))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.phone = Some(id.clone());
                            cx.notify();
                        })),
                );
            }
            col = col.child(ui::field("Phone", picker, &p));
        }
        col = col
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(space::XL))
                    .items_start()
                    .child(qr_column)
                    .child(guide),
            )
            .child(ui::muted(
                "When finished, turn off any manual Wi-Fi proxy on the phone.",
                &p,
            ));
        if android {
            col = col.child(self.render_android_shortcuts(cx));
        }
        if let Some(inv) = self.inventory.clone() {
            col = col.child(self.render_options(&inv, cx));
        }
        col.into_any_element()
    }

    fn render_android_shortcuts(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let open = self.show_dev_shortcuts;
        let header = disclosure_row(
            "dev-shortcuts",
            "Developer shortcuts",
            Some("Wireless debugging or USB".into()),
            open,
            &p,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.show_dev_shortcuts = !this.show_dev_shortcuts;
            cx.notify();
        }));
        if !open {
            return section_box(header, None, &p).into_any_element();
        }
        let pairing = self.inventory.as_ref().and_then(|i| i.pairing.clone());
        let pairing_text = match &pairing {
            Some(PairingState::Waiting { name }) => {
                Some(format!("Waiting for the phone to scan ({name})…"))
            }
            Some(PairingState::Paired { name }) => Some(format!("Paired with {name}. Connecting…")),
            Some(PairingState::Connected { name }) => Some(format!("Connected to {name}.")),
            Some(PairingState::Error { message }) => Some(message.clone()),
            Some(PairingState::Cancelled) | None => None,
        };
        let waiting = matches!(
            pairing,
            Some(PairingState::Waiting { .. }) | Some(PairingState::Paired { .. })
        );
        let pair_disabled = self.busy.is_some() || waiting;
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .px(px(space::LG))
            .pb(px(space::LG))
            .child(ui::muted(
                "On the phone: Developer options › Wireless debugging › Pair device with QR code.",
                &p,
            ))
            .child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .child(
                        Button::new("adb-pair")
                            .primary()
                            .px(px(12.0))
                            .label("Pair with QR code")
                            .disabled(pair_disabled)
                            .when(!pair_disabled, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run("pair", |b| b.devices_start_adb_pairing(json!({})), cx)
                            })),
                    )
                    .when(waiting, |d| {
                        d.child(
                            Button::new("adb-cancel")
                                .px(px(12.0))
                                .label("Cancel")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.pairing_qr = None;
                                    this.run(
                                        "pair-cancel",
                                        |b| b.devices_cancel_adb_pairing(json!({})),
                                        cx,
                                    )
                                })),
                        )
                    }),
            )
            .when_some(
                self.pairing_qr
                    .clone()
                    .filter(|_| waiting)
                    .and_then(|t| qr_matrix(&t)),
                |d, m| d.child(qr_card(m, 132.0, &p)),
            )
            .children(pairing_text.map(|t| ui::notice_text(t, &p)));
        let physical: Vec<AndroidDevice> = self
            .inventory
            .as_ref()
            .map(|i| {
                i.android
                    .iter()
                    .filter(|d| d.kind == AndroidKind::Physical)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        for device in physical {
            body = body.child(self.android_card(&device, false, cx));
        }
        section_box(
            header,
            Some(disclosure_body("dev-shortcuts-body", body)),
            &p,
        )
        .into_any_element()
    }

    // --- Simulator / Emulator --------------------------------------------------------

    fn render_automated(&mut self, android: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(inv) = self.inventory.clone() else {
            return ui::muted("Checking connected devices…", &p).into_any_element();
        };
        let metro = inv.metro.mode == MetroMode::Always
            || (inv.metro.mode == MetroMode::Auto && inv.metro.running);
        let mut col = div().flex().flex_col().gap(px(space::LG)).child(div().text_color(p.text_secondary.to_hsla()).child(if android {
            "Emulators connect through adb. No Wi-Fi or local network access needed."
        } else {
            "Simulators share this Mac’s network. Connect installs the certificate and turns on this Mac’s proxy."
        }));
        if metro {
            col = col.child(ui::callout(
                format!(
                    "{} on :8081. Connected devices can load the JS bundle from this Mac.",
                    if inv.metro.running {
                        "React Native detected: Metro is running"
                    } else {
                        "Metro steps are enabled; waiting for Metro"
                    }
                ),
                p.accent,
                &p,
            ));
        }
        let cards: Vec<AnyElement> = if android {
            let emulators: Vec<AndroidDevice> = inv
                .android
                .iter()
                .filter(|d| d.kind == AndroidKind::Emulator)
                .cloned()
                .collect();
            let proxied = emulators
                .iter()
                .filter(|d| android_connection(d).is_some())
                .count();
            emulators
                .iter()
                .map(|d| self.android_card(d, proxied == 1, cx))
                .collect()
        } else {
            inv.ios_simulators
                .clone()
                .iter()
                .map(|s| self.simulator_card(s, cx))
                .collect()
        };
        let available = if android {
            inv.adb_available
        } else {
            inv.simctl_available
        };
        let targets: Vec<(String, &'static str)> = if android {
            inv.android
                .iter()
                .filter(|d| d.kind == AndroidKind::Emulator && android_connection(d).is_none())
                .map(|d| (d.serial.clone(), "android"))
                .collect()
        } else {
            inv.ios_simulators
                .iter()
                .filter(|s| s.connection.is_none())
                .map(|s| (s.udid.clone(), "ios-simulator"))
                .collect()
        };
        let connect_all_disabled = self.busy.is_some() || targets.is_empty();
        // "Connect all" only earns its place with two or more unconnected devices; a single
        // device has its own Connect button.
        let show_connect_all = targets.len() > 1;
        let watching = format!(
            "{}{}",
            if android {
                format!("Watching adb · proxy :{}", inv.lan.proxy_port)
            } else {
                "Watching booted simulators".to_string()
            },
            if metro { " · Metro :8081" } else { "" }
        );
        if cards.is_empty() {
            let (title, detail) = match (android, available) {
                (true, false) => (
                    "No emulator running",
                    "Install Android SDK platform-tools, then start an emulator in Android Studio.",
                ),
                (true, true) => (
                    "No emulator running",
                    "Start one in Android Studio and it appears here automatically.",
                ),
                (false, false) => (
                    "No simulator booted",
                    "Install Xcode and its command-line tools, then boot a simulator.",
                ),
                (false, true) => (
                    "No simulator booted",
                    "Boot one in Xcode and it appears here automatically.",
                ),
            };
            // `.ds-empty`: dashed, centred, secondary text.
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(space::XS))
                    .px(px(space::XL))
                    .py(px(space::XXL))
                    .rounded(px(radii::CALLOUT))
                    .border_1()
                    .border_dashed()
                    .border_color(p.line_strong.to_hsla())
                    .text_color(p.text_secondary.to_hsla())
                    .child(ui::icon(
                        if android {
                            IconName::Bot
                        } else {
                            IconName::Smartphone
                        },
                        20.0,
                        p.text_secondary,
                    ))
                    .child(
                        div()
                            .mt(px(4.0))
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.text.to_hsla())
                            .child(title),
                    )
                    .child(div().text_center().child(detail)),
            );
        } else {
            col = col
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::LG))
                        .when(show_connect_all, |d| {
                            d.child(
                                Button::new("connect-all")
                                    .primary()
                                    .px(px(12.0))
                                    .label(if self.is_busy("connect-all") {
                                        "Connecting…"
                                    } else {
                                        "Connect all"
                                    })
                                    .disabled(connect_all_disabled)
                                    .when(!connect_all_disabled, |b| b.cursor_pointer())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let targets = targets.clone();
                                        this.run(
                                            "connect-all",
                                            move |b| {
                                                let mut last = json!({});
                                                for (id, platform) in targets {
                                                    last = b.devices_connect(
                                                        json!({ "platform": platform, "id": id }),
                                                    )?;
                                                }
                                                Ok(last)
                                            },
                                            cx,
                                        );
                                    })),
                            )
                        })
                        .child(div().flex_1())
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(11.0))
                                .text_color(p.muted.to_hsla())
                                .child(crate::components::motion::pulse(
                                    div().size(px(7.0)).rounded_full().bg(p.q_ok.to_hsla()),
                                    "dev-watch-dot",
                                    Animation::new(Duration::from_millis(1500))
                                        .with_easing(pulsating_between(0.25, 1.0)),
                                    0.7,
                                    |el, d| el.opacity(d),
                                ))
                                .child(SharedString::from(watching)),
                        ),
                )
                .children(cards);
        }
        col.child(self.render_options(&inv, cx)).into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn device_card(
        &self,
        key: String,
        glyph: IconName,
        name: String,
        chips: Vec<&'static str>,
        subtitle: String,
        connection: Option<DeviceConnection>,
        evidence: Evidence,
        connect: Value,
        is_simulator: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        // `manual`: the simulator is set up but the Mac proxy must be set by hand (no admin
        // rights). It counts as connected so Revert stays available, and tints like partial.
        let manual_proxy = connection
            .as_ref()
            .is_some_and(|c| c.proxy.status == "manual");
        let connected = connection
            .as_ref()
            .is_some_and(|c| c.proxy.status == "ok" || manual_proxy);
        let partial = manual_proxy
            || connection
                .as_ref()
                .is_some_and(|c| c.proxy.status == "ok" && c.cert.status != "ok");
        let failed = connection.as_ref().is_some_and(|c| {
            [&c.proxy.status, &c.cert.status, &c.metro.status]
                .iter()
                .any(|s| s.as_str() == "error")
        });
        let user_cert = connection
            .as_ref()
            .is_some_and(|c| c.cert.mode.as_deref() == Some("user") && c.cert.status != "ok");
        let busy = self.is_busy(&key);
        let any_busy = self.busy.is_some();
        // `.ds-dev`: `--line-strong` border; connected tints toward ok, partial/failed toward warn.
        let border = if failed || partial {
            p.q_warn.mix(p.line_strong, 50.0)
        } else if connected {
            p.q_ok.mix(p.line_strong, 45.0)
        } else {
            p.line_strong
        };
        let mut pills = div().flex().flex_wrap().gap(px(space::SM));
        if let Some(c) = &connection {
            pills = pills
                .child(Self::pill("Proxy", step_tone(&c.proxy.status), &p))
                .child(Self::pill("HTTPS", step_tone(&c.cert.status), &p))
                .when(
                    c.metro.status != "skipped" && c.metro.status != "off",
                    |d| d.child(Self::pill("Metro", step_tone(&c.metro.status), &p)),
                );
        }
        pills = pills.child(Self::pill(
            &if evidence.traffic {
                format!("Traffic · {}", evidence.count)
            } else {
                "Traffic".into()
            },
            if evidence.traffic {
                StepTone::Ok
            } else {
                StepTone::Idle
            },
            &p,
        ));
        let sim_reboot = is_simulator && connection.as_ref().is_some_and(|c| c.cert.status == "ok");
        let detail = connection
            .as_ref()
            .and_then(|c| c.cert.detail.clone().or_else(|| c.metro.detail.clone()));
        let sim_name = name.clone();
        let (k1, k2, k3, k4, k5) = (
            key.clone(),
            key.clone(),
            key.clone(),
            key.clone(),
            key.clone(),
        );
        let (c1, c2, c3, c4, c5) = (
            connect.clone(),
            connect.clone(),
            connect.clone(),
            connect.clone(),
            connect,
        );
        div()
            .flex()
            .gap(px(space::LG))
            .px(px(space::XL))
            .py(px(space::LG))
            .rounded(px(radii::CALLOUT))
            .border_1()
            .border_color(border.to_hsla())
            .bg(p.input.to_hsla())
            .child(
                div()
                    .size(px(34.0))
                    .flex_none()
                    .rounded(px(8.0))
                    .bg(p.raised.to_hsla())
                    .border_1()
                    .border_color(p.line.to_hsla())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(ui::icon(glyph, 17.0, p.text_secondary)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(name),
                            )
                            .children(chips.into_iter().map(|c| ui::chip(c, p.accent, &p))),
                    )
                    .child(
                        div()
                            .font_family(ui::mono(cx))
                            .text_size(px(11.0))
                            .text_color(p.muted.to_hsla())
                            .child(SharedString::from(subtitle)),
                    )
                    .child(pills)
                    .children(detail.map(|d| {
                        if failed {
                            ui::inline_error(d, &p)
                        } else {
                            ui::muted(d, &p)
                        }
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .items_end()
                    .when(!connected, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("connect-{key}")))
                                .primary()
                                .px(px(12.0))
                                .label(if busy { "Connecting…" } else { "Connect" })
                                .disabled(any_busy)
                                .when(!any_busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let c = c1.clone();
                                    this.run(k1.clone(), move |b| b.devices_connect(c), cx)
                                })),
                        )
                    })
                    .when(user_cert, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("certok-{key}")))
                                .primary()
                                .px(px(12.0))
                                .label("Certificate installed")
                                .disabled(any_busy)
                                .when(!any_busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let c = c2.clone();
                                    this.run(
                                        k2.clone(),
                                        move |b| b.devices_confirm_user_cert(c),
                                        cx,
                                    )
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("certagain-{key}")))
                                .label("Prepare certificate")
                                .disabled(any_busy)
                                .when(!any_busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let c = c3.clone();
                                    this.run(
                                        k3.clone(),
                                        move |b| b.devices_reopen_cert_installer(c),
                                        cx,
                                    )
                                })),
                        )
                    })
                    .when(failed, |d| {
                        let c = c4.clone();
                        let k = k4.clone();
                        d.child(
                            Button::new(SharedString::from(format!("retry-{key}")))
                                .label("Retry setup")
                                .disabled(any_busy)
                                .when(!any_busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let c = c.clone();
                                    this.run(k.clone(), move |b| b.devices_connect(c), cx)
                                })),
                        )
                    })
                    .when(sim_reboot, |d| {
                        let c = c5.clone();
                        let k = k5.clone();
                        let sim_name = sim_name.clone();
                        d.child(
                            Button::new(SharedString::from(format!("reboot-{key}")))
                                .small()
                                .ghost()
                                .label("Reboot Simulator")
                                .disabled(any_busy)
                                .when(!any_busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let c = c.clone();
                                    let msg = format!("Rebooting {sim_name}…");
                                    this.run(k.clone(), move |b| b.devices_reboot_simulator(c), cx);
                                    this.notice = msg;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(connected, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("revert-{key}")))
                                .label("Revert")
                                .disabled(any_busy)
                                .when(!any_busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let c = c4.clone();
                                    this.run(k4.clone(), move |b| b.devices_disconnect(c), cx)
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn android_card(
        &self,
        device: &AndroidDevice,
        sole_proxied: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = crate::store(cx).read(cx).snapshot.records.clone();
        let evidence = device_evidence(
            &rows,
            &android_record_ids(device, sole_proxied),
            &device.address.iter().cloned().collect::<Vec<_>>(),
            "android",
            0.0,
        );
        let mut chips = Vec::new();
        if matches!(device.image, AndroidImage::GoogleApis) {
            chips.push("Google APIs");
        }
        if device.rootable {
            chips.push("root");
        }
        match device.transport {
            AndroidTransport::Wifi => chips.push("Wireless debugging"),
            AndroidTransport::Usb => chips.push("USB"),
            AndroidTransport::Emulator => {}
        }
        let subtitle = format!(
            "{}{}{}",
            device.serial,
            device
                .release
                .as_ref()
                .map(|r| format!(" · Android {r}"))
                .unwrap_or_default(),
            device
                .api_level
                .map(|a| format!(" · API {a}"))
                .unwrap_or_default()
        );
        self.device_card(
            format!("android-{}", device.serial),
            IconName::Bot,
            device.name.clone(),
            chips,
            subtitle,
            android_connection(device),
            evidence,
            json!({ "platform": "android", "id": device.serial }),
            false,
            cx,
        )
    }

    fn simulator_card(&self, sim: &BootedSimulator, cx: &mut Context<Self>) -> AnyElement {
        let rows = crate::store(cx).read(cx).snapshot.records.clone();
        let evidence = device_evidence(
            &rows,
            &[format!("ios-simulator:{}", sim.udid)],
            &[],
            "ios",
            0.0,
        );
        self.device_card(
            format!("sim-{}", sim.udid),
            IconName::Smartphone,
            sim.name.clone(),
            vec!["Simulator"],
            format!(
                "{} · {}",
                simulator_runtime_label(&sim.name, &sim.runtime),
                sim.udid
            ),
            sim.connection.clone(),
            evidence,
            json!({ "platform": "ios-simulator", "id": sim.udid }),
            true,
            cx,
        )
    }

    /// `DeviceOptions.tsx`: collapsed `Options` and `Troubleshooting` sections under every mobile page.
    fn render_options(&self, inv: &DeviceInventory, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let metro = inv.metro.mode == MetroMode::Always
            || (inv.metro.mode == MetroMode::Auto && inv.metro.running);
        let options_row = disclosure_row("ds-options", "Options", None, self.show_options, &p)
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_options = !this.show_options;
                cx.notify();
            }));
        let options_body = self.show_options.then(|| {
            let mut modes: Vec<(SharedString, bool, SegHandler)> = Vec::new();
            for (mode, key, label) in [(MetroMode::Auto, "auto", "Auto"), (MetroMode::Always, "always", "Always"), (MetroMode::Off, "off", "Off")] {
                let handler: SegHandler = Box::new(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.run("options", move |b| b.devices_set_options(json!({ "metroMode": key })).map(|inv| json!({ "inventory": inv })), cx)
                }));
                modes.push((label.into(), inv.metro.mode == mode, handler));
            }
            let option = |id: &'static str, label: &'static str, checked: bool, field: &'static str, cx: &mut Context<Self>| {
                Checkbox::new(id).label(label).checked(checked).cursor_pointer().on_click(cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.run("options", move |b| b.devices_set_options(json!({ field: on })).map(|inv| json!({ "inventory": inv })), cx)
                }))
            };
            disclosure_body(
                "ds-options-body",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::MD))
                    .px(px(space::LG))
                    .pb(px(space::LG))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(space::MD))
                            .child(div().text_color(p.text_secondary.to_hsla()).child("React Native / Metro"))
                            .child(segmented("metro", modes, &p))
                            .child(div().flex_1().min_w(px(180.0)).child(ui::muted("Wi-Fi guidance appears only while Metro runs on :8081. Always also shows Metro on automated setup cards.", &p))),
                    )
                    .child(option("opt-reapply", "Re-apply when an emulator restarts or adb reconnects", inv.options.reapply, "reapply", cx))
                    .child(option("opt-revert", "Revert proxies set by Streamglass when it quits", inv.options.revert_on_quit, "revertOnQuit", cx))
                    .child(option("opt-auto", "Connect new emulators and simulators automatically", inv.options.auto_connect, "autoConnect", cx)),
            )
        });
        let help_row = disclosure_row("ds-help", "Troubleshooting", None, self.show_help, &p)
            .on_click(cx.listener(|this, _, _, cx| {
                this.show_help = !this.show_help;
                cx.notify();
            }));
        let help_body = self.show_help.then(|| {
            let server = inv.lan.address.clone().unwrap_or_else(|| "this Mac’s Wi-Fi IP address".into());
            let tips: [String; 6] = [
                if metro {
                    "React Native app shows a white screen: check the Metro row for the bundle request, then the app’s JS errors. A Metro status check alone isn’t enough.".into()
                } else {
                    "Building a React Native app? Start Metro; its row appears automatically.".into()
                },
                "HTTPS rows without bodies: the certificate isn’t trusted by the app, or the app pins certificates. Add the domain to the TLS allowlist and reconnect.".into(),
                "Still no traffic from a phone: forget the Wi-Fi network on the phone, join it again (the same network as this Mac), then set the proxy again. This clears a stale or cached proxy.".into(),
                format!(
                    "Set the proxy manually: iPhone, Settings › Wi-Fi › ⓘ › Configure Proxy › Manual. Android, Settings › Wi-Fi › the network › Edit › Advanced › Proxy › Manual (names vary by phone). Use server {server} and port {port}, save, then make a new request.",
                    port = inv.lan.proxy_port
                ),
                "Device lost internet: press Revert. For a manual Wi-Fi proxy, set Proxy back to Off on the device.".into(),
                "Traffic checks need capture to be running; paused capture can hide them.".into(),
            ];
            let mut body = div().flex().flex_col().gap(px(4.0)).px(px(12.0)).pb(px(12.0)).text_color(p.text_secondary.to_hsla());
            for tip in tips {
                body = body.child(div().flex().gap(px(6.0)).child(div().flex_none().child("•")).child(div().flex_1().min_w(px(0.0)).child(SharedString::from(tip))));
            }
            body = body.child(div().flex().pt(px(4.0)).child(Button::new("opt-tls").small().label("TLS allowlist").cursor_pointer().on_click(|_, _, cx| Self::open_tls_settings(cx))));
            disclosure_body("ds-help-body", body)
        });
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .child(section_box(options_row, options_body, &p))
            .child(section_box(help_row, help_body, &p))
            .into_any_element()
    }
}

impl Render for ConnectDeviceWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let platform = Platform::of(self.page);

        // `.ds-navigation`: sub-tabs on the left, the platform segmented control on the right.
        let platform_items: Vec<(SharedString, bool, SegHandler)> = Platform::ALL
            .into_iter()
            .map(|option| {
                let handler: SegHandler =
                    Box::new(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_page(option.page(false), cx)
                    }));
                (
                    SharedString::from(option.label()),
                    platform == option,
                    handler,
                )
            })
            .collect();
        let sub_tabs = (platform != Platform::Mac).then(|| {
            let automated_label = if platform == Platform::Ios {
                "Simulator"
            } else {
                "Emulator"
            };
            let mut tabs = div().flex().gap(px(space::XXS));
            for (automated, label) in [(false, "Real device"), (true, automated_label)] {
                let selected = is_automated(self.page) == automated;
                tabs = tabs.child(
                    div()
                        .id(SharedString::from(format!("subtab-{label}")))
                        .px(px(space::LG))
                        .pt(px(space::SM))
                        .pb(px(space::MD))
                        .cursor_pointer()
                        .text_size(px(typography::BASE))
                        .border_b_2()
                        .border_color(if selected {
                            p.accent.to_hsla()
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .text_color(if selected {
                            p.text.to_hsla()
                        } else {
                            p.text_secondary.to_hsla()
                        })
                        .when(!selected, |d| d.hover(|s| s.bg(p.hover.to_hsla())))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_page(platform.page(automated), cx)
                        })),
                );
            }
            tabs
        });
        let navigation = div()
            .flex()
            .flex_none()
            .items_end()
            .gap(px(space::LG))
            .min_h(px(36.0))
            .border_b_1()
            .border_color(p.line.to_hsla())
            .children(sub_tabs)
            .child(div().flex_1())
            .child(
                div()
                    .pb(px(4.0))
                    .child(segmented("platform", platform_items, &p)),
            );

        let body = match self.page {
            SetupPage::Mac => self.render_mac(cx),
            SetupPage::IosDevice => self.render_real(false, cx),
            SetupPage::AndroidDevice => self.render_real(true, cx),
            SetupPage::IosSimulator => self.render_automated(false, cx),
            SetupPage::AndroidEmulator => self.render_automated(true, cx),
        };
        // Switching platform or sub-tab replays a short fade/slide (the id is the page; typing or
        // inventory pushes on one page never restart it). Reduced motion shows the end state.
        let body = crate::components::motion::fade_slide_up(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(space::LG))
                .child(body),
            SharedString::from(format!("ds-page-{}", page_key(self.page))),
            6.0,
            crate::theme::motion::DETAILS_MS,
        );
        let saved_targets = self
            .listing
            .as_ref()
            .map(|l| l.saved_proxy_targets.clone())
            .unwrap_or_default();
        let monitor_denied = self.page == SetupPage::Mac
            && self
                .listing
                .as_ref()
                .is_some_and(|l| l.monitor_needs_manual_proxy);
        let manual_proxy = (matches!(self.page, SetupPage::Mac | SetupPage::IosSimulator)
            && (self.show_manual_proxy || monitor_denied))
            .then(|| self.render_manual_proxy(self.manual_proxy_denied || monitor_denied, cx));
        let busy = self.busy.is_some();
        let busy_key = self.busy.clone();
        crate::components::window_drag_root(
            div()
                .key_context(contexts::AUX_WINDOW)
                .track_focus(&self.focus)
                .on_action(cx.listener(|_, _: &CloseAuxWindow, window, cx| {
                    crate::components::close_current_window(window, cx)
                }))
                .size_full()
                .flex()
                .flex_col()
                .bg(p.bg.to_hsla())
                .text_color(p.text.to_hsla())
                .text_size(px(typography::BASE))
                .child(crate::components::aux_window_header("Connect a device", &p))
                .child(
                    div()
                        .id("ds-scroll")
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_y_scroll()
                        .p(px(space::XXL))
                        .flex()
                        .flex_col()
                        .gap(px(space::LG))
                        .child(navigation)
                        .when_some(busy_key.clone(), |d, key| {
                            d.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(space::MD))
                                    .text_size(px(11.5))
                                    .text_color(p.text_secondary.to_hsla())
                                    .child(crate::components::motion::pulse(
                                        div().size(px(7.0)).rounded_full().bg(p.accent.to_hsla()),
                                        "ds-busy-dot",
                                        Animation::new(Duration::from_millis(900))
                                            .with_easing(pulsating_between(0.3, 1.0)),
                                        0.7,
                                        |el, d| el.opacity(d),
                                    ))
                                    .child(busy_label(&key)),
                            )
                        })
                        // Errors and notices slide in once per message (id includes the text).
                        .when(!self.error.is_empty(), |d| {
                            d.child(crate::components::motion::fade_slide_down(
                                ui::inline_error(self.error.clone(), &p),
                                SharedString::from(format!("ds-error-{}", self.error)),
                                space::XS,
                                crate::theme::motion::FAST_MS,
                            ))
                        })
                        .when(!self.notice.is_empty(), |d| {
                            // A trailing ellipsis marks progress ("Rebooting…"); anything else is a result.
                            let line = if self.notice.ends_with('…') {
                                ui::inline_notice(self.notice.clone(), &p)
                            } else {
                                ui::inline_success(self.notice.clone(), &p)
                            };
                            d.child(crate::components::motion::fade_slide_down(
                                line,
                                SharedString::from(format!("ds-notice-{}", self.notice)),
                                space::XS,
                                crate::theme::motion::FAST_MS,
                            ))
                        })
                        .children(manual_proxy)
                        .child(body),
                )
                .child(
                    crate::components::WindowFooter::new(&p)
                        .leading(
                            // The leading side may shrink so Done always stays visible.
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .min_w_0()
                                .overflow_hidden()
                                .child(
                                    Button::new("revert-all")
                                        .small()
                                        .ghost()
                                        .label("Revert all proxies")
                                        .disabled(busy)
                                        .when(!busy, |b| b.cursor_pointer())
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.run(
                                                "revert-all",
                                                |b| b.devices_revert_all(json!({})),
                                                cx,
                                            )
                                        })),
                                )
                                // One short count instead of a label per saved target; the
                                // tooltip lists them.
                                .when_some(saved_proxies_summary(&saved_targets), |d, summary| {
                                    d.child(
                                        div()
                                            .id("saved-proxies")
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .tooltip_text(saved_targets.join("\n"))
                                            .child(ui::muted(summary, &p)),
                                    )
                                }),
                        )
                        // Secondary on purpose: the page's own CTAs (Enable capture, Turn on, Connect)
                        // carry the primary emphasis. Closing through the window being clicked in
                        // keeps the press from being lost.
                        .child(crate::components::secondary_button(
                            "setup-done",
                            "Done",
                            |_, window, cx| crate::components::close_current_window(window, cx),
                        )),
                ),
        )
    }
}

/// Footer summary of saved proxy targets: `1 saved proxy`, `3 saved proxies`, or nothing.
fn saved_proxies_summary(targets: &[String]) -> Option<String> {
    match targets.len() {
        0 => None,
        1 => Some("1 saved proxy".to_string()),
        n => Some(format!("{n} saved proxies")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_proxy_summary_counts_targets() {
        assert_eq!(saved_proxies_summary(&[]), None);
        assert_eq!(
            saved_proxies_summary(&["mac:Wi-Fi".into()]).as_deref(),
            Some("1 saved proxy")
        );
        let three = ["a".to_string(), "b".into(), "c".into()];
        assert_eq!(
            saved_proxies_summary(&three).as_deref(),
            Some("3 saved proxies")
        );
    }

    #[test]
    fn qr_matrix_has_finder_patterns() {
        let m = qr_matrix("https://192.168.1.20:9091/setup").expect("encodes");
        assert!(
            m.width >= 21 && (m.width - 17) % 4 == 0,
            "QR sizes are 17 + 4·version"
        );
        assert_eq!(m.modules.len(), m.width * m.width);
        let w = m.width;
        for (ox, oy) in [(0, 0), (w - 7, 0), (0, w - 7)] {
            for i in 0..7 {
                assert!(
                    m.is_dark(ox + i, oy) && m.is_dark(ox + i, oy + 6),
                    "finder border"
                );
                assert!(
                    m.is_dark(ox, oy + i) && m.is_dark(ox + 6, oy + i),
                    "finder border"
                );
            }
            assert!(!m.is_dark(ox + 1, oy + 1), "finder ring is light");
            assert!(m.is_dark(ox + 3, oy + 3), "finder center is dark");
        }
        assert!(!m.is_dark(w, 0), "out of range is light");
        assert_eq!(
            qr_matrix("WIFI:T:ADB;S:studio-x;P:123456;;").map(|m| m.width > 0),
            Some(true)
        );
    }

    #[test]
    fn pages_and_platforms() {
        assert_eq!(Platform::of(SetupPage::AndroidEmulator), Platform::Android);
        assert_eq!(
            Platform::Ios.page(false),
            SetupPage::IosDevice,
            "mobile opens on Real device"
        );
        assert_eq!(Platform::Android.page(true), SetupPage::AndroidEmulator);
        assert!(is_automated(SetupPage::IosSimulator) && !is_automated(SetupPage::Mac));
    }

    #[test]
    fn runtime_labels_and_steps() {
        assert_eq!(
            simulator_runtime_label("iPhone 16", "com.apple.CoreSimulator.SimRuntime.iOS-18-2"),
            "iOS 18.2"
        );
        assert_eq!(
            simulator_runtime_label("iPad Air", "com.apple.CoreSimulator.SimRuntime.iOS-17-5"),
            "iPadOS 17.5"
        );
        assert_eq!(simulator_runtime_label("x", "custom"), "custom");
        assert_eq!(step_tone("ok"), StepTone::Ok);
        assert_eq!(step_tone("error"), StepTone::Warn);
        assert_eq!(step_tone("pending"), StepTone::Idle);
        assert_eq!(step_tone("manual"), StepTone::Idle);
    }

    #[test]
    fn manual_proxy_opens_the_matching_settings_pane() {
        assert_eq!(
            manual_proxy_settings(Some("Wi-Fi")).0,
            "Open Wi-Fi settings"
        );
        assert_eq!(manual_proxy_settings(None).0, "Open Wi-Fi settings");
        let (label, url) = manual_proxy_settings(Some("USB 10/100/1000 LAN"));
        assert_eq!(label, "Open Network settings");
        assert!(url.starts_with("x-apple.systempreferences:"));
    }

    #[test]
    fn permission_replies_ask_for_manual_proxy_instead_of_an_error() {
        assert!(reply_needs_manual_proxy(
            &json!({ "partial": true, "message": "x" })
        ));
        assert!(reply_needs_manual_proxy(
            &json!({ "ok": true, "connection": { "proxy": { "status": "manual" } } })
        ));
        assert!(!reply_needs_manual_proxy(
            &json!({ "ok": true, "connection": { "proxy": { "status": "ok" } } })
        ));
        assert_eq!(
            first_sentence("Simulator certificate installed. Set the Mac proxy manually."),
            "Simulator certificate installed."
        );
        assert_eq!(first_sentence("Done"), "Done");
    }

    #[test]
    fn evidence_scopes_to_ids_and_detects_https() {
        let mut a = crate::bridge::synthetic_row("a", "GET", "https://api.test/x", 1000.0);
        a.device_id = Some("ios-simulator:U1".into());
        a.ssl_inspected = Some(true);
        a.status_code = Some(200);
        let mut b =
            crate::bridge::synthetic_row("b", "GET", "http://10.0.0.5:8081/index.bundle", 1001.0);
        b.device = "10.0.0.5".into();
        b.client_is_local = Some(false);
        b.status_code = Some(200);
        let rows = vec![a, b];
        let sim = device_evidence(&rows, &["ios-simulator:U1".into()], &[], "ios", 0.0);
        assert_eq!(
            (sim.traffic, sim.https, sim.count, sim.metro),
            (true, HttpsEvidence::Ok, 1, false)
        );
        let phone = device_evidence(&rows, &[], &[], "ios", 0.0);
        assert_eq!((phone.count, phone.metro), (1, true));
        assert_eq!(
            device_evidence(&rows, &[], &[], "ios", 2_000_000.0).count,
            0,
            "since filters older rows"
        );
    }

    #[test]
    fn null_listing_is_not_an_error() {
        assert_eq!(
            parse_listing(Value::Null),
            Ok(None),
            "a bridge with no device service answers null"
        );
        let empty = empty_listing();
        assert!(!empty.monitor_enabled && empty.network_services.is_empty());
        let round_trip = parse_listing(serde_json::to_value(&empty).unwrap()).unwrap();
        assert_eq!(round_trip, Some(empty), "a real listing still parses");
        assert!(
            parse_listing(json!({ "simulators": 3 })).is_err(),
            "malformed listings still report"
        );
    }

    #[test]
    fn page_keys_are_unique() {
        let keys = [
            SetupPage::Mac,
            SetupPage::IosDevice,
            SetupPage::IosSimulator,
            SetupPage::AndroidDevice,
            SetupPage::AndroidEmulator,
        ]
        .map(page_key);
        for (i, a) in keys.iter().enumerate() {
            assert!(keys.iter().skip(i + 1).all(|b| a != b));
        }
    }
}
