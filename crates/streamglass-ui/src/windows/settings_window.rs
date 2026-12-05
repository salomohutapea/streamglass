//! Settings window (`App.tsx:511` `AuxWindow kind="settings"`, 860×700, spec §3.F).
//!
//! Sections in order: Proxy (LAN access), HTTPS / TLS, Storage, Export, Agent (MCP) and Appearance.
//! The form hydrates **once** from the first engine state received (`FEATURE_CONTRACTS.md:199`):
//! later engine pushes never overwrite what the user is typing. Save writes `tlsDomains`,
//! `listenHost`, `lanAllowedDestinations`, `inspectedStorageMiB`, `exportIncludeMetadata`, and `proxyPort` through
//! `UiBackendBridge::settings_update` (the engine validates) and closes the window. The
//! "Forget approved devices after 24 hours" toggle and LAN approvals apply immediately.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::{Disableable as _, Icon, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use streamglass_core::{LanPendingRequest, Settings, SettingsUpdate};

use super::ui;
use crate::actions::{CloseAuxWindow, contexts};
use crate::bridge::{ApprovalDecision, McpStatus, SettingsSection};
use crate::menu::MenuWindowRole;
use crate::state::StoreEvent;
use crate::theme::{StreamglassPalette, ThemeMode, metrics};

/// Proxy port bounds (`aria-invalid` outside them).
pub const PORT_MIN: u16 = 1024;
pub const PORT_MAX: u16 = 65535;
pub const PORT_ERROR: &str = "Use a whole number from 1024 to 65535.";
/// Helper under a valid `Proxy port` (`App.tsx` settings pane).
pub const PORT_HINT: &str =
    "Devices and apps connect to this port. Changing it restarts the listener.";
/// Helper under "Allow devices on the local network".
pub const LAN_HINT: &str =
    "For phones and Android. Only devices you approve can connect; use a trusted network.";
/// "Keep up to" choices for inspected HTTPS captures (`SecurityPrompts.tsx:148`).
pub const STORAGE_CHOICES: [(u32, &str); 5] = [
    (256, "256 MiB"),
    (512, "512 MiB"),
    (1024, "1 GiB (default)"),
    (2048, "2 GiB"),
    (4096, "4 GiB"),
];

impl SettingsSection {
    pub const ALL: [SettingsSection; 6] = [
        Self::Proxy,
        Self::Tls,
        Self::Storage,
        Self::Export,
        Self::Agent,
        Self::Appearance,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Proxy => "Proxy",
            Self::Tls => "HTTPS / TLS",
            Self::Storage => "Storage",
            Self::Export => "Export",
            Self::Agent => "Agent (MCP)",
            Self::Appearance => "Appearance",
        }
    }
}

// ---------------------------------------------------------------------------
// Draft (pure, unit-tested)
// ---------------------------------------------------------------------------

/// The editable Settings form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDraft {
    pub proxy_port: String,
    pub lan_enabled: bool,
    pub tls_domains: Vec<String>,
    pub lan_destinations: String,
    pub inspected_storage_mib: u32,
    pub export_include_metadata: bool,
}

impl SettingsDraft {
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            proxy_port: settings.proxy_port.to_string(),
            lan_enabled: settings.listen_host == "0.0.0.0",
            tls_domains: if settings.tls_domains.is_empty() {
                vec![String::new()]
            } else {
                settings.tls_domains.clone()
            },
            lan_destinations: settings.lan_allowed_destinations.join("\n"),
            inspected_storage_mib: settings.inspected_storage_mib,
            export_include_metadata: settings.export_include_metadata,
        }
    }

    /// Whole number in 1024..=65535.
    pub fn port(&self) -> Option<u16> {
        let text = self.proxy_port.trim();
        if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse::<u32>()
            .ok()
            .filter(|p| (u32::from(PORT_MIN)..=u32::from(PORT_MAX)).contains(p))
            .map(|p| p as u16)
    }

    pub fn port_error(&self) -> Option<&'static str> {
        self.port().is_none().then_some(PORT_ERROR)
    }

    pub fn normalized_domains(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for domain in &self.tls_domains {
            let domain = domain.trim().to_lowercase();
            if !domain.is_empty() && !out.contains(&domain) {
                out.push(domain);
            }
        }
        out
    }

    pub fn normalized_destinations(&self) -> Vec<String> {
        self.lan_destinations
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn listen_host(&self) -> &'static str {
        if self.lan_enabled {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        }
    }

    /// Whether saving would change the engine settings.
    pub fn is_dirty(&self, baseline: &Settings) -> bool {
        self.port() != Some(baseline.proxy_port)
            || self.listen_host() != baseline.listen_host
            || self.normalized_domains() != baseline.tls_domains
            || self.normalized_destinations() != baseline.lan_allowed_destinations
            || self.inspected_storage_mib != baseline.inspected_storage_mib
            || self.export_include_metadata != baseline.export_include_metadata
    }

    /// The `settings_update` payload Save sends.
    pub fn to_update(&self) -> Result<SettingsUpdate, &'static str> {
        let port = self.port().ok_or(PORT_ERROR)?;
        Ok(SettingsUpdate {
            proxy_port: Some(port),
            listen_host: Some(self.listen_host().to_string()),
            tls_domains: Some(self.normalized_domains()),
            lan_allowed_destinations: Some(self.normalized_destinations()),
            inspected_storage_mib: Some(self.inspected_storage_mib),
            export_include_metadata: Some(self.export_include_metadata),
            ..Default::default()
        })
    }
}

/// "Loads once from the first state received".
#[derive(Debug, Clone, Default)]
pub struct DraftHydration {
    hydrated: bool,
}

impl DraftHydration {
    /// Returns the draft only the first time a connected snapshot is offered.
    pub fn offer(&mut self, connected: bool, settings: &Settings) -> Option<SettingsDraft> {
        if self.hydrated || !connected {
            return None;
        }
        self.hydrated = true;
        Some(SettingsDraft::from_settings(settings))
    }

    pub fn is_hydrated(&self) -> bool {
        self.hydrated
    }
}

/// `expiryLabel`: "expires in 6 hours" from an approval time (seconds).
pub fn expiry_label(approved_at: Option<f64>, ttl_seconds: u64, now_seconds: f64) -> String {
    let Some(approved_at) = approved_at.filter(|a| *a > 0.0) else {
        return String::new();
    };
    if ttl_seconds == 0 {
        return String::new();
    }
    let left = approved_at + ttl_seconds as f64 - now_seconds;
    if left <= 0.0 {
        "expiring".into()
    } else if left < 3600.0 {
        "expires in under an hour".into()
    } else if left < 86400.0 {
        let hours = (left / 3600.0).round() as u64;
        format!(
            "expires in {hours} hour{}",
            if hours == 1 { "" } else { "s" }
        )
    } else {
        let days = (left / 86400.0).round() as u64;
        format!("expires in {days} day{}", if days == 1 { "" } else { "s" })
    }
}

/// "About N large (5 MB) responses" (5 MB JSON ≈ 12.4 MiB stored).
pub fn large_response_estimate(mib: u32) -> u32 {
    (f64::from(mib) / 12.4).floor() as u32
}

pub(crate) fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// LAN device list (shared with Connect a device)
// ---------------------------------------------------------------------------

/// Resolve a waiting/refused LAN device (Allow device / Deny).
pub fn lan_decide(address: String, allow: bool, cx: &mut App) {
    let bridge = crate::bridge(cx);
    cx.background_executor()
        .spawn(async move {
            let decision = if allow {
                ApprovalDecision::Allow
            } else {
                ApprovalDecision::Deny
            };
            if let Err(error) = bridge.approve_lan(address, decision) {
                tracing::warn!(%error, "LAN decision failed");
            }
        })
        .detach();
}

/// Forget an approved LAN device (× Remove device).
pub fn lan_forget(address: String, cx: &mut App) {
    let bridge = crate::bridge(cx);
    cx.background_executor()
        .spawn(async move {
            if let Err(error) = bridge.settings_forget_lan_device(address) {
                tracing::warn!(%error, "forget LAN device failed");
            }
        })
        .detach();
}

/// `LanDeviceList`: waiting (Deny / Allow device), approved (with expiry, ×) and refused (Allow).
pub fn lan_device_list(id_prefix: &str, cx: &App) -> AnyElement {
    let p = ui::palette(cx);
    let store = crate::store(cx).read(cx);
    let settings = &store.snapshot.settings.settings;
    let names = &store.device_names;
    let requests: &[LanPendingRequest] = &store.snapshot.lan_requests;
    let ttl = store.snapshot.lan_device_ttl_seconds;
    let now = now_seconds();
    let label = |address: &str, p: &StreamglassPalette| {
        let mut d = div()
            .flex()
            .flex_col()
            .child(div().child(SharedString::from(address.to_string())));
        if let Some(name) = names.get(address).filter(|n| n.as_str() != address) {
            d = d.child(ui::muted(format!("Unverified network name: {name}"), p));
        }
        d
    };
    let mut col = div().flex().flex_col().gap(px(6.0));
    let waiting: Vec<&LanPendingRequest> = requests.iter().filter(|r| !r.denied).collect();
    let refused: Vec<&LanPendingRequest> = requests.iter().filter(|r| r.denied).collect();
    if !waiting.is_empty() {
        col = col.child(
            div()
                .text_size(px(11.0))
                .text_color(p.q_warn.to_hsla())
                .child("Waiting for approval"),
        );
        for item in waiting {
            let (a1, a2) = (item.address.clone(), item.address.clone());
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().child(label(&item.address, &p)))
                    .child(
                        Button::new(SharedString::from(format!(
                            "{id_prefix}-deny-{}",
                            item.address
                        )))
                        .label("Deny")
                        .cursor_pointer()
                        .on_click(move |_, _, cx| lan_decide(a1.clone(), false, cx)),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "{id_prefix}-allow-{}",
                            item.address
                        )))
                        .primary()
                        .label("Allow device")
                        .cursor_pointer()
                        .on_click(move |_, _, cx| lan_decide(a2.clone(), true, cx)),
                    ),
            );
        }
    }
    if settings.lan_devices.is_empty() {
        col = col.child(ui::muted("No approved devices yet.", &p));
    } else {
        for address in &settings.lan_devices {
            let a = address.clone();
            let expiry = if settings.lan_device_expiry {
                expiry_label(
                    settings.lan_device_approvals.get(address).copied(),
                    ttl,
                    now,
                )
            } else {
                String::new()
            };
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().child(label(address, &p)))
                    .when(!expiry.is_empty(), |d| d.child(ui::muted(expiry, &p)))
                    .child(
                        Button::new(SharedString::from(format!("{id_prefix}-forget-{address}")))
                            .label("×")
                            .small()
                            .ghost()
                            .tooltip("Remove device")
                            .cursor_pointer()
                            .on_click(move |_, _, cx| lan_forget(a.clone(), cx)),
                    ),
            );
        }
    }
    if !refused.is_empty() {
        col = col.child(
            div()
                .text_size(px(11.0))
                .text_color(p.muted.to_hsla())
                .child("Refused"),
        );
        for item in refused {
            let a = item.address.clone();
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().flex_1().child(label(&item.address, &p)))
                    .child(
                        Button::new(SharedString::from(format!(
                            "{id_prefix}-reallow-{}",
                            item.address
                        )))
                        .label("Allow")
                        .small()
                        .cursor_pointer()
                        .on_click(move |_, _, cx| lan_decide(a.clone(), true, cx)),
                    ),
            );
        }
    }
    col.into_any_element()
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

pub struct SettingsWindow {
    section: SettingsSection,
    hydration: DraftHydration,
    draft: Option<SettingsDraft>,
    port: Entity<InputState>,
    destinations: Entity<TextareaState>,
    domains: Vec<Entity<InputState>>,
    domain_subscriptions: Vec<Subscription>,
    mcp: Option<McpStatus>,
    mcp_busy: bool,
    mcp_error: String,
    mcp_feedback: String,
    busy: bool,
    error: String,
    focus: FocusHandle,
    handle: AnyWindowHandle,
    _subscriptions: Vec<Subscription>,
}

impl SettingsWindow {
    pub fn new(
        initial_section: Option<SettingsSection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = crate::store(cx);
        let port = ui::input(window, cx, "9090", "");
        let destinations = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(3)
                .placeholder("staging.example.internal\n10.20.0.0/16")
        });
        let store_sub = cx.subscribe_in(
            &store,
            window,
            |this: &mut Self, store, event: &StoreEvent, window, cx| {
                if matches!(event, StoreEvent::Changed) {
                    let (connected, settings) = {
                        let s = store.read(cx);
                        (s.connected, s.snapshot.settings.settings.clone())
                    };
                    this.hydrate(connected, &settings, window, cx);
                    if let Some(status) = store.read(cx).mcp_status.clone() {
                        this.mcp = Some(status);
                    }
                    cx.notify();
                }
            },
        );
        let port_sub = cx.subscribe(&port, |this: &mut Self, state, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(draft) = this.draft.as_mut()
            {
                draft.proxy_port = state.read(cx).value().to_string();
                cx.notify();
            }
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut this = Self {
            section: initial_section.unwrap_or_default(),
            hydration: DraftHydration::default(),
            draft: None,
            port,
            destinations,
            domains: Vec::new(),
            domain_subscriptions: Vec::new(),
            mcp: None,
            mcp_busy: false,
            mcp_error: String::new(),
            mcp_feedback: String::new(),
            busy: false,
            error: String::new(),
            focus,
            handle: window.window_handle(),
            _subscriptions: vec![store_sub, port_sub],
        };
        let (connected, settings) = {
            let s = store.read(cx);
            (s.connected, s.snapshot.settings.settings.clone())
        };
        this.hydrate(connected, &settings, window, cx);
        ui::spawn_bridge(
            cx,
            |b| b.mcp_status(),
            |this: &mut Self, result, _| match result {
                Ok(status) => this.mcp = Some(status),
                Err(e) => this.mcp_error = e,
            },
        );
        crate::set_focused_menu_role(MenuWindowRole::Editor, cx);
        this
    }

    /// Route to a section (sidebar TLS link, "Change port" banner, palette "Settings: Agent (MCP)").
    pub fn set_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        self.section = section;
        cx.notify();
    }

    fn hydrate(
        &mut self,
        connected: bool,
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.hydration.offer(connected, settings) else {
            return;
        };
        ui::set_input(&self.port, draft.proxy_port.clone(), window, cx);
        let dest = draft.lan_destinations.clone();
        self.destinations
            .update(cx, |s, cx| s.set_value(dest, window, cx));
        self.domains.clear();
        self.domain_subscriptions.clear();
        for domain in draft.tls_domains.clone() {
            self.push_domain_row(None, domain, window, cx);
        }
        self.draft = Some(draft);
    }

    fn push_domain_row(
        &mut self,
        after: Option<usize>,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<InputState> {
        let placeholder = if self.domains.is_empty() {
            "api.example.com"
        } else {
            "*.example.com"
        };
        let state = ui::input(window, cx, placeholder, value);
        let sub = cx.subscribe_in(
            &state,
            window,
            |this: &mut Self, state, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let at = this.domains.iter().position(|d| d == state);
                    let row = this.push_domain_row(at, String::new(), window, cx);
                    row.update(cx, |s, cx| s.focus(window, cx));
                    cx.notify();
                }
            },
        );
        let at = after
            .map(|i| i + 1)
            .unwrap_or(self.domains.len())
            .min(self.domains.len());
        self.domains.insert(at, state.clone());
        self.domain_subscriptions.push(sub);
        state
    }

    fn collect_draft(&self, cx: &App) -> Option<SettingsDraft> {
        let mut draft = self.draft.clone()?;
        draft.proxy_port = ui::value_of(&self.port, cx);
        draft.tls_domains = self.domains.iter().map(|d| ui::value_of(d, cx)).collect();
        draft.lan_destinations = self.destinations.read(cx).value().to_string();
        Some(draft)
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(draft) = self.collect_draft(cx) else {
            return;
        };
        let update = match draft.to_update() {
            Ok(update) => update,
            Err(e) => {
                self.error = e.into();
                cx.notify();
                return;
            }
        };
        self.busy = true;
        self.error.clear();
        cx.notify();
        let handle = self.handle;
        ui::spawn_bridge(
            cx,
            move |b| b.settings_update(update),
            move |this: &mut Self, result, cx| {
                this.busy = false;
                match result {
                    Ok(_) => ui::close_window(handle, cx),
                    Err(e) => this.error = e,
                }
            },
        );
    }

    fn set_expiry(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let update = SettingsUpdate {
            lan_device_expiry: Some(enabled),
            ..Default::default()
        };
        ui::spawn_bridge(
            cx,
            move |b| b.settings_update(update),
            |this: &mut Self, result, _| {
                if let Err(e) = result {
                    this.error = e;
                }
            },
        );
    }

    fn mcp_call(
        &mut self,
        cx: &mut Context<Self>,
        op: impl FnOnce(&dyn crate::bridge::UiBackendBridge) -> crate::bridge::BridgeResult<McpStatus>
        + Send
        + 'static,
        feedback: &'static str,
    ) {
        self.mcp_busy = true;
        self.mcp_error.clear();
        self.mcp_feedback.clear();
        cx.notify();
        ui::spawn_bridge(cx, op, move |this: &mut Self, result, _| {
            this.mcp_busy = false;
            match result {
                Ok(status) => {
                    this.mcp_error = status.warning.clone().unwrap_or_default();
                    this.mcp = Some(status);
                    this.mcp_feedback = feedback.into();
                }
                Err(e) => this.mcp_error = e,
            }
        });
    }

    // --- sections ---------------------------------------------------------

    fn render_proxy(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(draft) = self.draft.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        let store = crate::store(cx).read(cx);
        let snapshot = &store.snapshot;
        let expiry = snapshot.settings.settings.lan_device_expiry;
        let lan_addresses = if snapshot.lan_addresses.is_empty() {
            "None".to_string()
        } else {
            snapshot.lan_addresses.join(", ")
        };
        let port_error = draft.port_error();
        let running = snapshot.settings.proxy_running;
        let dl = |k: &'static str, v: String| {
            div()
                .flex()
                .gap(px(12.0))
                .child(
                    div()
                        .w(px(110.0))
                        .text_color(p.text_secondary.to_hsla())
                        .child(k),
                )
                .child(div().child(SharedString::from(v)))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(ui::field(
                "Proxy port",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().w_full().child(Input::new(&self.port)))
                    .child(match port_error {
                        Some(error) => ui::error_text(error, &p),
                        None => ui::muted(PORT_HINT, &p),
                    }),
                &p,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(Checkbox::new("lan-enabled").label("Allow devices on the local network").checked(draft.lan_enabled).cursor_pointer().on_click(
                        cx.listener(|this, checked: &bool, _, cx| {
                            if let Some(d) = this.draft.as_mut() {
                                d.lan_enabled = *checked;
                            }
                            cx.notify();
                        }),
                    ))
                    .child(ui::muted(LAN_HINT, &p)),
            )
            .child(ui::divider(&p))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(ui::setting_summary_icon(
                        IconName::ShieldCheck,
                        "Approved devices",
                        "Only these devices can use the proxy over the network. A new one is refused until you allow it.",
                        &p,
                    ))
                    .child(lan_device_list("settings", cx)),
            )
            .child(Checkbox::new("lan-expiry").label("Forget approved devices after 24 hours").checked(expiry).cursor_pointer().on_click(cx.listener(
                |this, checked: &bool, _, cx| this.set_expiry(*checked, cx),
            )))
            .child(ui::muted(
                "Office and shared Wi-Fi reassign addresses, so an old approval could pass to another device. Applies immediately; allowing a device again starts a new 24-hour window.",
                &p,
            ))
            .child(ui::field(
                "LAN destinations",
                div().flex().flex_col().gap(px(4.0)).child(Textarea::new(&self.destinations).h(px(72.0))).child(ui::muted(
                    "Private hosts, IPs or CIDR ranges that approved devices may reach, one per line. Blocked by default: this Mac, private and VPN ranges. Simulators and adb reverse are not restricted.",
                    &p,
                )),
                &p,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(dl("Proxy port", if running { snapshot.settings.settings.proxy_port.to_string() } else { "Stopped".into() }))
                    .child(dl("LAN addresses", lan_addresses))
                    .child(dl("Backend", if store.connected { "In-process engine".into() } else { "Disconnected".into() })),
            )
            .into_any_element()
    }

    fn render_tls(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        if self.draft.is_none() {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        }
        let mut rows = div().flex().flex_col().gap(px(6.0));
        for (index, state) in self.domains.iter().enumerate() {
            rows = rows.child(
                div()
                    .flex()
                    .gap(px(6.0))
                    .items_center()
                    .child(div().flex_1().child(Input::new(state)))
                    .child(
                        Button::new(SharedString::from(format!("tls-remove-{index}")))
                            .label("×")
                            .small()
                            .ghost()
                            .tooltip("Remove domain")
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if index < this.domains.len() {
                                    this.domains.remove(index);
                                }
                                cx.notify();
                            })),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(ui::setting_summary_icon(
                IconName::ShieldCheck,
                "HTTPS inspection",
                "Only these domains are decrypted. Others show the destination only.",
                &p,
            ))
            .child(ui::field("TLS domain allowlist", rows, &p))
            // `+ Add domain` is full width; the setup button below stays compact.
            .child(
                Button::new("tls-add")
                    .icon(Icon::new(IconName::Plus))
                    .label("Add domain")
                    .w_full()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        let row = this.push_domain_row(None, String::new(), window, cx);
                        row.update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                    })),
            )
            .child(ui::muted(
                "One per row. *.example.com matches subdomains.",
                &p,
            ))
            .child(ui::muted(
                "Trust the certificate on each device to inspect HTTPS.",
                &p,
            ))
            .child(
                div().flex().child(
                    Button::new("tls-setup")
                        .label("Device and certificate setup…")
                        .px(px(12.0))
                        .cursor_pointer()
                        .on_click(|_, _, cx| {
                            crate::request_route(
                                crate::bridge::UtilityWindowRoute::ConnectDevice { page: None },
                                cx,
                            )
                        }),
                ),
            )
            .into_any_element()
    }

    fn render_storage(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(draft) = self.draft.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        let mut choices = div().flex().flex_wrap().gap(px(4.0));
        for (mib, label) in STORAGE_CHOICES {
            choices = choices.child(
                Button::new(SharedString::from(format!("storage-{mib}")))
                    .label(label)
                    .small()
                    .selected(draft.inspected_storage_mib == mib)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(d) = this.draft.as_mut() {
                            d.inspected_storage_mib = mib;
                        }
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(ui::setting_summary_icon(
                IconName::Archive,
                "Inspected HTTPS captures",
                "Up to 5000 captures. Oldest unpinned are dropped when full.",
                &p,
            ))
            .child(ui::field("Keep up to", choices, &p))
            .child(ui::muted(
                format!(
                    "About {} large (5 MB) responses. Lowering the limit drops the oldest captures on save; other traffic has its own 256 MiB budget.",
                    large_response_estimate(draft.inspected_storage_mib)
                ),
                &p,
            ))
            .child(
                div().flex().child(Button::new("storage-clear").label("Clear all captures…").px(px(12.0)).danger().cursor_pointer().on_click(|_, window, cx| {
                    window.dispatch_action(Box::new(crate::actions::ClearCaptures), cx);
                })),
            )
            .into_any_element()
    }

    fn render_export(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(draft) = self.draft.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(ui::setting_summary_icon(
                IconName::ArrowDownToLine,
                "Request, response, and SSE export",
                "Choose whether exported files contain only the body or include headers, status codes, and event fields.",
                &p,
            ))
            .child(
                Checkbox::new("export-include-metadata")
                    .label("Include metadata properties in exports")
                    .checked(draft.export_include_metadata)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let Some(d) = this.draft.as_mut() {
                            d.export_include_metadata = *checked;
                        }
                        cx.notify();
                    })),
            )
            .child(ui::muted(
                "Off by default: exports contain only the body or SSE event data. When enabled, exports include URL, method, status code, headers, and SSE event metadata, with JSON bodies formatted as JSON objects.",
                &p,
            ))
            .into_any_element()
    }

    fn render_agent(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let mcp = self.mcp.clone();
        let running = mcp.as_ref().is_some_and(|m| m.running);
        let status = match &mcp {
            None => "Checking…",
            Some(m) if m.running => "Running",
            Some(_) => "Stopped",
        };
        let toggle_disabled = mcp.is_none() || self.mcp_busy;
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .items_center()
                    .child(div().size(px(9.0)).rounded(px(5.0)).bg(if running { p.signal_online.to_hsla() } else { p.muted.to_hsla() }))
                    .child(div().flex().flex_col().child(ui::strong("AI agent MCP")).child(ui::muted(status, &p))),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(6.0))
                    .child(div().pt(px(1.0)).flex_none().child(ui::icon(IconName::TriangleAlert, 14.0, p.muted)))
                    .child(div().flex_1().min_w(px(0.0)).child(ui::muted(
                        "Agents can read captured requests, cookies and tokens, and may send them to their provider.",
                        &p,
                    ))),
            )
            .child(ui::muted(
                "Off until you enable it, and runs only while the app is open. Streamglass asks you before an agent sends requests, redirects traffic, unlocks HTTPS sites, runs new JavaScript or loads a workspace.",
                &p,
            ))
            .child(
                div().flex().child(
                    Button::new("mcp-toggle")
                        .label(if self.mcp_busy { "Updating…" } else if running { "Disable MCP server" } else { "Enable MCP server" })
                        .px(px(12.0))
                        .disabled(toggle_disabled)
                        .when(!toggle_disabled, |b| b.cursor_pointer())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.mcp_call(cx, move |b| b.mcp_set_enabled(!running), "");
                        })),
                ),
            );
        if let Some(m) = &mcp {
            let mono = ui::mono(cx);
            col = col
                .child(ui::field(
                    "URL",
                    div().px(px(8.0)).py(px(4.0)).rounded(px(5.0)).border_1().border_color(p.line.to_hsla()).bg(p.input.to_hsla()).font_family(mono.clone()).child(SharedString::from(if m.url.is_empty() { "—".to_string() } else { m.url.clone() })),
                    &p,
                ))
                .child(ui::field(
                    "Bearer token",
                    div().px(px(8.0)).py(px(4.0)).rounded(px(5.0)).border_1().border_color(p.line.to_hsla()).bg(p.input.to_hsla()).font_family(mono).child(SharedString::from(if m.token_masked.is_empty() { "••••••••".to_string() } else { m.token_masked.clone() })),
                    &p,
                ))
                .child(
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(Button::new("mcp-copy").label("Copy config").px(px(12.0)).cursor_pointer().on_click(cx.listener(|this, _, _, cx| {
                            ui::spawn_bridge(cx, |b| b.mcp_copy_config(), |this: &mut Self, result, cx| match result {
                                Ok(text) => {
                                    ui::copy_text(text, cx);
                                    this.mcp_feedback = "HTTP copied.".into();
                                }
                                Err(_) => this.mcp_feedback = "Could not copy.".into(),
                            });
                            let _ = this;
                        })))
                        .child(Button::new("mcp-rotate").label("Rotate token").px(px(12.0)).disabled(self.mcp_busy).when(!self.mcp_busy, |b| b.cursor_pointer()).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.mcp_call(cx, |b| b.mcp_rotate_token(), "Token rotated. Update your connected clients with the new config.");
                            },
                        ))),
                );
            if !m.redirect_approvals.is_empty() {
                let mut list = div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .pt(px(2.0))
                    .child(ui::strong("Previous redirect approvals"))
                    .child(ui::muted(
                        "These saved servers no longer grant approval. Streamglass now asks for the specific redirect.",
                        &p,
                    ));
                for target in m.redirect_approvals.clone() {
                    let t = target.clone();
                    list = list.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(div().flex_1().child(ui::code(target.clone(), &p, cx)))
                            .child(
                                Button::new(SharedString::from(format!("mcp-forget-{target}")))
                                    .label("Remove")
                                    .small()
                                    .ghost()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let t = t.clone();
                                        this.mcp_call(cx, move |b| b.mcp_forget_redirect(t), "");
                                    })),
                            ),
                    );
                }
                col = col.child(ui::divider(&p)).child(list);
            }
        }
        if !self.mcp_error.is_empty() {
            col = col.child(ui::error_text(self.mcp_error.clone(), &p));
        }
        let feedback = self.mcp_feedback.clone();
        col.when(!feedback.is_empty(), |d| {
            d.child(ui::notice_text(feedback, &p))
        })
        .into_any_element()
    }

    fn render_appearance(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let store = crate::store(cx).read(cx);
        let theme = store.prefs.theme;
        let glass_chrome = store.prefs.glass_chrome;
        let zoom = store.prefs.ui_zoom_factor();
        let zoom_step =
            |id: &'static str, label: &'static str, change: crate::prefs::ZoomChange| {
                Button::new(id)
                    .label(label)
                    .small()
                    .cursor_pointer()
                    .on_click(move |_, _, cx| crate::zoom::change(change, cx))
            };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(ui::field(
                "Theme",
                div()
                    .flex()
                    .gap(px(4.0))
                    .child(
                        Button::new("theme-dark")
                            .label("Dark")
                            .small()
                            .selected(theme == ThemeMode::Dark)
                            .cursor_pointer()
                            .on_click(|_, _, cx| crate::set_theme(ThemeMode::Dark, cx)),
                    )
                    .child(
                        Button::new("theme-light")
                            .label("Light")
                            .small()
                            .selected(theme == ThemeMode::Light)
                            .cursor_pointer()
                            .on_click(|_, _, cx| crate::set_theme(ThemeMode::Light, cx)),
                    ),
                &p,
            ))
            .child(ui::field(
                "Interface zoom",
                div()
                    .flex()
                    .gap(px(4.0))
                    .items_center()
                    .child(zoom_step("zoom-out", "−", crate::prefs::ZoomChange::Out))
                    .child(zoom_step(
                        "zoom-reset",
                        "Actual size",
                        crate::prefs::ZoomChange::Reset,
                    ))
                    .child(zoom_step("zoom-in", "+", crate::prefs::ZoomChange::In))
                    .child(ui::muted(format!("{:.0}%", zoom * 100.0), &p)),
                &p,
            ))
            .child(ui::field(
                "Liquid Glass chrome",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .gap(px(4.0))
                            .child(
                                Button::new("glass-chrome-on")
                                    .label("On")
                                    .small()
                                    .selected(glass_chrome)
                                    .cursor_pointer()
                                    .on_click(|_, _, cx| {
                                        let store = crate::store(cx);
                                        store.update(cx, |s, cx| {
                                            s.set_glass_chrome(true);
                                            cx.emit(crate::state::StoreEvent::Changed);
                                            cx.notify();
                                        });
                                        cx.refresh_windows();
                                    }),
                            )
                            .child(
                                Button::new("glass-chrome-off")
                                    .label("Off")
                                    .small()
                                    .selected(!glass_chrome)
                                    .cursor_pointer()
                                    .on_click(|_, _, cx| {
                                        let store = crate::store(cx);
                                        store.update(cx, |s, cx| {
                                            s.set_glass_chrome(false);
                                            cx.emit(crate::state::StoreEvent::Changed);
                                            cx.notify();
                                        });
                                        crate::components::glass::park_all_windows(cx);
                                        cx.refresh_windows();
                                    }),
                            ),
                    )
                    .child(ui::muted(
                        "Uses macOS Liquid Glass / translucency on toolbar capsules and floating surfaces; falls back automatically under Reduce Transparency.",
                        &p,
                    )),
                &p,
            ))
            .into_any_element()
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let compact = window.viewport_size().width < px(metrics::SETTINGS_NAV_HORIZONTAL_AT);
        let mut nav = div().flex().gap(px(2.0)).bg(p.sidebar.to_hsla());
        nav = if compact {
            nav.flex_row().flex_wrap().p(px(8.0))
        } else {
            nav.flex_col()
                .w(px(metrics::SETTINGS_NAV_WIDTH))
                .flex_none()
                .px(px(8.0))
                .py(px(12.0))
        };
        for section in SettingsSection::ALL {
            let selected = self.section == section;
            nav = nav.child(
                div()
                    .id(SharedString::from(format!(
                        "settings-nav-{}",
                        section.label()
                    )))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .text_size(px(11.0))
                    .cursor_pointer()
                    .when(selected, |d| {
                        d.bg(p.selection.to_hsla())
                            .text_color(p.selection_text.to_hsla())
                    })
                    .when(!selected, |d| {
                        d.text_color(p.muted.to_hsla())
                            .hover(|s| s.bg(p.hover.to_hsla()))
                    })
                    .child(section.label())
                    .on_click(cx.listener(move |this, _, _, cx| this.set_section(section, cx))),
            );
        }
        let pane = match self.section {
            SettingsSection::Proxy => self.render_proxy(cx),
            SettingsSection::Tls => self.render_tls(cx),
            SettingsSection::Storage => self.render_storage(cx),
            SettingsSection::Export => self.render_export(cx),
            SettingsSection::Agent => self.render_agent(cx),
            SettingsSection::Appearance => self.render_appearance(cx),
        };
        // Switching sections replays a short fade/slide; the id changes per section so typing or
        // engine pushes inside one section never restart it. Reduced motion shows the end state.
        let pane = crate::components::motion::fade_slide_up(
            div().w_full().child(pane),
            SharedString::from(format!("settings-pane-{}", self.section.label())),
            6.0,
            crate::theme::motion::DETAILS_MS,
        );
        let port_ok = self.collect_draft(cx).is_some_and(|d| d.port().is_some());
        let body = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .when(compact, |d| d.flex_col())
            // Wide: the nav is a left column (right border). Compact (< 620px): it becomes a
            // horizontal tab strip above the pane (bottom border).
            .child(
                nav.when(compact, |d| d.border_b_1())
                    .when(!compact, |d| d.border_r_1())
                    .border_color(p.line.to_hsla()),
            )
            .child(
                div()
                    .id("settings-pane")
                    .flex_1()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .px(px(22.0))
                    .py(px(18.0))
                    .child(pane),
            );
        let save_disabled = self.busy || !port_ok;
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
                .text_size(px(crate::theme::typography::BASE))
                .child(crate::components::aux_window_header("Settings", &p))
                .when(!self.error.is_empty(), |d| {
                    d.child(
                        div()
                            .px(px(16.0))
                            .py(px(6.0))
                            .child(ui::error_text(self.error.clone(), &p)),
                    )
                })
                .child(body)
                .child(
                    crate::components::WindowFooter::new(&p)
                        // Cancel closes through the window it is clicked in, so it never goes
                        // through a stale handle.
                        .child(crate::components::cancel_button(
                            "settings-cancel",
                            |_, window, cx| crate::components::close_current_window(window, cx),
                        ))
                        .child(crate::components::primary_button(
                            "settings-save",
                            if self.busy {
                                "Saving…"
                            } else {
                                "Save settings"
                            },
                            save_disabled,
                            cx.listener(|this, _, _, cx| this.save(cx)),
                        )),
                )
                .font_weight(FontWeight::NORMAL),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            proxy_port: 9090,
            listen_host: "127.0.0.1".into(),
            tls_domains: vec!["api.example.com".into()],
            lan_allowed_destinations: vec!["10.20.0.0/16".into()],
            inspected_storage_mib: 1024,
            ..Settings::default()
        }
    }

    #[test]
    fn hydrates_once_from_first_connected_state() {
        let mut hydration = DraftHydration::default();
        assert!(
            hydration.offer(false, &settings()).is_none(),
            "waits for a connected state"
        );
        let draft = hydration
            .offer(true, &settings())
            .expect("first connected state hydrates");
        assert_eq!(draft.proxy_port, "9090");
        assert_eq!(draft.tls_domains, vec!["api.example.com"]);
        assert!(!draft.lan_enabled);
        let mut later = settings();
        later.proxy_port = 7000;
        assert!(
            hydration.offer(true, &later).is_none(),
            "later engine pushes never overwrite the form"
        );
        assert!(hydration.is_hydrated());
    }

    #[test]
    fn dirty_tracking_and_update_payload() {
        let base = settings();
        let mut draft = SettingsDraft::from_settings(&base);
        assert!(!draft.is_dirty(&base));
        draft.tls_domains = vec![
            " API.example.com ".into(),
            "".into(),
            "api.example.com".into(),
        ];
        assert!(
            !draft.is_dirty(&base),
            "trims, lowercases, dedups and drops blank rows"
        );
        draft.tls_domains.push("*.example.org".into());
        assert!(draft.is_dirty(&base));
        draft.lan_enabled = true;
        draft.lan_destinations = "10.20.0.0/16\n\n staging.internal ".into();
        draft.inspected_storage_mib = 2048;
        draft.export_include_metadata = true;
        let update = draft.to_update().unwrap();
        assert_eq!(update.listen_host.as_deref(), Some("0.0.0.0"));
        assert_eq!(
            update.tls_domains.unwrap(),
            vec!["api.example.com", "*.example.org"]
        );
        assert_eq!(
            update.lan_allowed_destinations.unwrap(),
            vec!["10.20.0.0/16", "staging.internal"]
        );
        assert_eq!(update.inspected_storage_mib, Some(2048));
        assert_eq!(update.export_include_metadata, Some(true));
        assert_eq!(update.proxy_port, Some(9090));
    }

    #[test]
    fn port_validation() {
        let mut draft = SettingsDraft::from_settings(&settings());
        for bad in ["", "80", "1023", "65536", "9090.5", "-1", "abc"] {
            draft.proxy_port = bad.into();
            assert_eq!(draft.port_error(), Some(PORT_ERROR), "{bad}");
            assert!(draft.to_update().is_err());
        }
        for good in ["1024", "65535", " 8080 "] {
            draft.proxy_port = good.into();
            assert!(draft.port().is_some(), "{good}");
        }
    }

    #[test]
    fn empty_allowlist_starts_with_one_blank_row() {
        let draft = SettingsDraft::from_settings(&Settings::default());
        assert_eq!(draft.tls_domains, vec![String::new()]);
        assert!(draft.normalized_domains().is_empty());
    }

    #[test]
    fn expiry_labels() {
        let ttl = 86_400;
        assert_eq!(expiry_label(None, ttl, 100.0), "");
        assert_eq!(expiry_label(Some(1000.0), 0, 1000.0), "");
        assert_eq!(
            expiry_label(Some(1000.0), ttl, 1000.0 + 86_400.0),
            "expiring"
        );
        assert_eq!(
            expiry_label(Some(1000.0), ttl, 1000.0 + 86_400.0 - 60.0),
            "expires in under an hour"
        );
        assert_eq!(
            expiry_label(Some(0.5), ttl, 0.5 + 3600.0 * 18.0),
            "expires in 6 hours"
        );
        assert_eq!(
            expiry_label(Some(10.0), 7 * 86_400, 10.0),
            "expires in 7 days"
        );
    }

    #[test]
    fn storage_estimate_and_sections() {
        assert_eq!(large_response_estimate(1024), 82);
        assert_eq!(large_response_estimate(256), 20);
        assert_eq!(
            SettingsSection::ALL.map(|s| s.label()),
            [
                "Proxy",
                "HTTPS / TLS",
                "Storage",
                "Export",
                "Agent (MCP)",
                "Appearance"
            ]
        );
    }
}
