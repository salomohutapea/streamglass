//! Sidebar (`App.tsx:525`, `F/DomainTree.tsx`, spec §3.A "Sidebar", §2.3).
//!
//! Pinned (default): `prefs.sidebar_width` (180–420, default 216) with the splitter owned by
//! [`super::WorkbenchRoot`]. Unpinned: a 48px icon rail that expands over the table while hovered.
//!
//! Sections: pin button · Library (All requests / SSE / Pinned / Saved with counts) · Paused
//! (pending gates) · Favorites · Applications (collapsible, pin on hover/focus) · Devices
//! (collapsible, `+`, per-device Pin / ⋯ menu, floating Customize device editor) · Domains tree
//! (host → two path levels, 40 busiest, allowlist dot, count↔⋮ swap, hidden-domains footer) · sticky footer
//! (sidebar filter ⇧⌘F with Esc clear, TLS allowlist link).
//!
//! The domain tree is drawn with plain rows inside the single sidebar scroll area (the
//! gpui-component `Tree` owns its own scroll view, which would nest a second scroller); the data
//! comes from [`AppStore::domain_tree_items`] (`domain-tree.mjs` port).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::motion::{MotionStatus, Transition, transition_with_status};
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, DismissEvent, Entity, FocusHandle,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, ParentElement as _, Pixels, Point, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, anchored, deferred, div,
    ease_out_quint,
};

use super::common::{self, TooltipText as _, icon};
use crate::actions::{ClearSidebarFilter, OpenConnectDevice, contexts};
use crate::bridge::{SettingsSection, UtilityWindowRoute};
use crate::components::motion::ease_out_cubic;
use crate::components::{
    GlassLayer, GlassRadius, GlassSpec, GlassStyle, disclosure_header, fade_in, fade_slide_right,
    focus_ring_inset_shadow, focus_ring_shadow, focusable_button, focusable_button_inset, glass,
    glass_capsule, glass_scope_begin, glass_scope_sweep, menu_shadow, rotating_chevron,
};
use crate::overlays::walkthrough::{
    targets, unregister_walkthrough_targets, walkthrough_holds_sidebar, walkthrough_target,
};
use crate::prefs::{DEVICE_LABEL_NAME_MAX, DeviceIcon, DeviceLabel, FavoriteKind};
use crate::state::{
    ActiveOverlay, AppStore, DomainFilter, DomainNode, Library, StoreEvent, matches_sidebar,
};
use crate::theme::{
    ActiveStreamglassTheme, Color, StreamglassPalette, metrics, motion, radii, space, typography,
};

/// Default color of a new device label (`editDevice`).
pub const DEFAULT_DEVICE_COLOR: &str = "#7db3ff";

/// Maximum width used by the hover flyout panel (clamped from saved sidebar width).
const SIDEBAR_HOVER_MAX_WIDTH: f32 = 320.0;

/// Width of the floating Customize device popover.
const DEVICE_EDITOR_WIDTH: f32 = 240.0;

/// Six opaque `#rrggbb` device-label swatches: `(stored_dark_hex, light_render_hex, label)`.
/// Stored values are always 7-character `#rrggbb` so they pass [`DeviceLabel::is_valid`]; light
/// mode renders the darker partner for contrast on light surfaces and selection fills.
pub const DEVICE_SWATCHES: [(&str, &str, &str); 6] = [
    ("#7db3ff", "#2f6fc4", "Sky"),
    ("#6b8bff", "#2b4edd", "Blue"),
    ("#3ecf8e", "#136c47", "Green"),
    ("#e8a23d", "#87530c", "Amber"),
    ("#f26d6a", "#aa312e", "Red"),
    ("#c58cf0", "#8a4fc7", "Purple"),
];

/// Width of the unpinned hover flyout, respecting the user's saved sidebar width within bounds.
#[must_use]
pub fn hover_panel_width(saved_width: f32) -> f32 {
    saved_width.clamp(metrics::SIDEBAR_HOVER_WIDTH, SIDEBAR_HOVER_MAX_WIDTH)
}

/// Resolve a stored `#rrggbb` device tint for the active theme palette.
#[must_use]
pub fn resolve_device_tint(stored: &str, palette: &StreamglassPalette) -> Color {
    if !palette.mode.is_dark()
        && let Some((_, light_hex, _)) = DEVICE_SWATCHES
            .iter()
            .find(|(dark_hex, _, _)| dark_hex.eq_ignore_ascii_case(stored))
        && let Some(color) = Color::parse(light_hex)
    {
        return color;
    }
    Color::parse(stored).unwrap_or(palette.text_secondary)
}

const ON_ALLOWLIST: &str = "on TLS allowlist";

/// Marks a TLS-allowlisted domain with a small dot on the row's left edge. It sits over the row's
/// empty indent, so it never takes width from the domain name.
fn allowlist_dot(selected: bool, palette: &StreamglassPalette) -> impl IntoElement {
    const SIZE: f32 = 4.0;
    div()
        .absolute()
        .left(px(1.0))
        .top_0()
        .bottom_0()
        .flex()
        .items_center()
        .child(
            div().size(px(SIZE)).rounded_full().bg(if selected {
                palette.selection_get
            } else {
                palette.q_get
            }
            .to_hsla()),
        )
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// `appBadgeInitials`: first two letters/digits, upper-cased, `?` when none.
pub fn app_badge_initials(name: &str) -> String {
    let initials: String = name
        .trim()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .collect();
    if initials.is_empty() {
        "?".into()
    } else {
        initials.to_uppercase()
    }
}

/// `appBadgeHue`: FNV-1a over code points, modulo 360.
pub fn app_badge_hue(key: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for c in key.chars() {
        hash ^= c as u32;
        hash = hash.wrapping_mul(16_777_619);
    }
    hash % 360
}

/// Badge fill `hsl(hue 48% 30%)`, dark enough for white initials across all hues.
pub fn app_badge_color(name: &str, id: &str) -> gpui_kit::Hsla {
    let hue = app_badge_hue(if id.is_empty() { name } else { id });
    gpui_kit::hsla(hue as f32 / 360., 0.48, 0.30, 1.)
}

/// Device icon from the label override or the traffic platform (`DeviceIcon`).
pub fn device_icon(label_icon: Option<DeviceIcon>, platform: &str) -> IconName {
    let name = match label_icon {
        Some(DeviceIcon::Android) => "android",
        Some(DeviceIcon::Ios) => "ios",
        Some(DeviceIcon::Mac) => "mac",
        Some(DeviceIcon::Generic) => "generic",
        _ => platform,
    };
    match name {
        "android" => IconName::Bot,
        "ios" => IconName::Smartphone,
        "mac" => IconName::Laptop,
        _ => IconName::Globe,
    }
}

/// Stable id of a domain row (`host + path`).
pub fn domain_node_id(node: &DomainNode) -> String {
    format!("{}{}", node.host, node.path.as_deref().unwrap_or(""))
}

/// Flatten the tree into visible rows (`(level, node)`), honoring expanded ids, plus the
/// "+N more paths" footnotes as `(level, None, more)`.
pub fn visible_domain_rows<'a>(
    nodes: &'a [DomainNode],
    expanded: &HashSet<String>,
) -> Vec<(usize, Option<&'a DomainNode>, usize)> {
    fn walk<'a>(
        nodes: &'a [DomainNode],
        level: usize,
        expanded: &HashSet<String>,
        out: &mut Vec<(usize, Option<&'a DomainNode>, usize)>,
    ) {
        for node in nodes {
            out.push((level, Some(node), 0));
            if !node.children.is_empty() && expanded.contains(&domain_node_id(node)) {
                walk(&node.children, level + 1, expanded, out);
                if node.more > 0 {
                    out.push((level + 1, None, node.more));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(nodes, 0, expanded, &mut out);
    out
}

/// Whether a domain row is the active domain filter.
pub fn domain_row_active(active: Option<&DomainFilter>, node: &DomainNode) -> bool {
    active.is_some_and(|a| a.host == node.host && a.path == node.path)
}

/// Note under the tree (`DomainTree.tsx`).
pub fn domain_tree_note(
    tree_empty: bool,
    visible_empty: bool,
    hidden_count: usize,
) -> Option<&'static str> {
    if tree_empty {
        Some(if hidden_count > 0 {
            "All domains are hidden."
        } else {
            "Hosts appear when they send traffic."
        })
    } else if visible_empty {
        Some("No matching domains.")
    } else {
        None
    }
}

/// Validated device label from the inline editor (`saveDeviceLabel`).
pub fn device_label_from_editor(name: &str, color: &str, icon: DeviceIcon) -> Option<DeviceLabel> {
    let label = DeviceLabel {
        name: name.trim().chars().take(DEVICE_LABEL_NAME_MAX).collect(),
        color: color.trim().to_ascii_lowercase(),
        icon,
    };
    label.is_valid().then_some(label)
}

/// `selectLibrary`: library + clear device and application.
pub fn select_library(store: &mut AppStore, library: Library) {
    store.filters.library = library;
    store.filters.device = None;
    store.filters.application = None;
}

/// `selectDevice`: device (or all) + clear application, library back to all.
pub fn select_device(store: &mut AppStore, device: Option<String>) {
    store.filters.device = device;
    store.filters.application = None;
    store.filters.library = Library::All;
}

/// `selectApplication`.
pub fn select_application(store: &mut AppStore, application: String) {
    store.filters.application = Some(application);
    store.filters.device = None;
    store.filters.library = Library::All;
}

// ---------------------------------------------------------------------------
// Row tracking & keyboard navigation
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RowKey {
    Library(usize),
    Paused(String),
    FavApp(String),
    FavDevice(String),
    FavDomain(String),
    App(String),
    Device(String),
    Domain(String),
    HiddenDomain(String),
}

#[derive(Clone, Debug)]
enum NavAction {
    Library(Library),
    Paused(String),
    App(String),
    Device(String),
    Domain(DomainFilter),
    RestoreDomain(String),
}

#[derive(Clone, Debug)]
enum RowMenuTarget {
    Device {
        id: String,
        name: String,
        pinned: bool,
    },
    Domain(String),
}

#[derive(Clone, Debug)]
struct NavEntry {
    key: RowKey,
    action: NavAction,
    expand_id: Option<String>,
    menu: Option<RowMenuTarget>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RailKey {
    Toggle,
    Library(usize),
    Paused,
    App(String),
    Device(String),
    Domains,
    Filter,
    Tls,
}

#[derive(Clone, Debug)]
enum RailAction {
    TogglePin,
    Library(Library),
    Paused(String),
    App(String),
    Device(String),
    OpenDomains,
    FocusFilter,
    OpenTls,
}

#[derive(Clone, Debug)]
struct RailEntry {
    key: RailKey,
    action: RailAction,
}

fn step_index(len: usize, current: Option<usize>, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match (current, forward) {
        (None, true) => 0,
        (None, false) => len - 1,
        (Some(i), true) => (i + 1) % len,
        (Some(i), false) => (i + len - 1) % len,
    })
}

fn paused_badge_text(count: usize) -> String {
    if count > 9 {
        "9+".into()
    } else {
        count.to_string()
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

struct DeviceEditor {
    device_id: String,
    name: Entity<InputState>,
    color: String,
    icon: DeviceIcon,
    error: Option<String>,
    anchor_y: Option<Pixels>,
    /// Enter in the name field saves the label.
    _enter: Subscription,
}

pub struct Sidebar {
    store: Entity<AppStore>,
    filter: Entity<InputState>,
    list_focus: FocusHandle,
    rail_focus: FocusHandle,
    domains_collapsed: bool,
    expanded: HashSet<String>,
    rail_hovered: bool,
    hovered_row: Option<RowKey>,
    focused_nav: Option<RowKey>,
    focused_rail: Option<RailKey>,
    nav_entries: Vec<NavEntry>,
    rail_entries: Vec<RailEntry>,
    editor: Option<DeviceEditor>,
    domain_menu: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    domain_menu_host: Option<String>,
    device_menu: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    device_menu_id: Option<String>,
    app_icon_cache: HashMap<String, (String, Arc<gpui_kit::Image>)>,
    _subscriptions: Vec<Subscription>,
    /// Re-renders on window focus changes (glass is only used while the window is key).
    activation: Option<Subscription>,
}

impl Sidebar {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter (⇧⌘F)"));
        let list_focus = cx.focus_handle().tab_stop(true);
        let rail_focus = cx.focus_handle().tab_stop(true);
        let subscriptions = vec![
            cx.subscribe_in(
                &store,
                window,
                |this, store, event: &StoreEvent, window, cx| {
                    if !matches!(event, StoreEvent::Changed | StoreEvent::MenuStateChanged) {
                        return;
                    }
                    if this.editor.as_ref().is_some_and(|editor| {
                        !matches!(&store.read(cx).overlay, ActiveOverlay::CustomizeDevice { device_id } if device_id == &editor.device_id)
                    }) {
                        this.editor = None;
                    }
                    let editor_hidden = this.editor.as_ref().is_some_and(|editor| {
                        let state = store.read(cx);
                        state.prefs.sidebar_sections.devices
                            || !state.devices_rc().iter().any(|device| {
                                device.id == editor.device_id
                                    && matches_sidebar(&state.filters.sidebar_query, &[&state.device_display_name(&device.id), &device.id])
                            })
                    });
                    if editor_hidden {
                        this.close_editor(cx);
                    }
                    let query = store.read(cx).filters.sidebar_query.clone();
                    if this.filter.read(cx).value().as_ref() != query {
                        this.filter
                            .update(cx, |i, cx| i.set_value(query, window, cx));
                    }
                    cx.notify();
                },
            ),
            cx.subscribe_in(&filter, window, |_, input, event: &InputEvent, _, cx| {
                match event {
                    InputEvent::Change => {
                        let value = input.read(cx).value().to_string();
                        common::update_store(cx, false, |s, _| s.filters.sidebar_query = value);
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                    _ => {}
                }
            }),
        ];
        Self {
            store,
            filter,
            list_focus,
            rail_focus,
            domains_collapsed: false,
            expanded: HashSet::new(),
            rail_hovered: false,
            hovered_row: None,
            focused_nav: None,
            focused_rail: None,
            nav_entries: Vec::new(),
            rail_entries: Vec::new(),
            editor: None,
            domain_menu: None,
            domain_menu_host: None,
            device_menu: None,
            device_menu_id: None,
            app_icon_cache: HashMap::new(),
            _subscriptions: subscriptions,
            activation: None,
        }
    }

    /// ⇧⌘F.
    pub fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    /// Unpinned rail hover (driven by the root's pointer tracking so the overlay never flickers).
    pub fn set_rail_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.rail_hovered != hovered {
            self.rail_hovered = hovered;
            if !hovered && !self.store.read(cx).prefs.sidebar_pinned {
                self.close_editor(cx);
            }
            cx.notify();
        }
    }

    pub fn rail_hovered(&self) -> bool {
        self.rail_hovered
    }

    /// Whether a context menu or the Customize device popover is currently open in the sidebar.
    pub fn has_active_popover(&self) -> bool {
        self.domain_menu.is_some() || self.device_menu.is_some() || self.editor.is_some()
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): open the Customize device
    /// editor exactly as the row's menu action does.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_open_editor(
        &mut self,
        device_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_editor(device_id, None, window, cx);
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): toggle a domain-tree row
    /// exactly as its twisty does.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_toggle_expanded(&mut self, id: String, cx: &mut Context<Self>) {
        self.toggle_expanded(id, cx);
    }

    fn set_hovered_row(&mut self, key: RowKey, hovered: bool, cx: &mut Context<Self>) {
        if hovered {
            if self.hovered_row.as_ref() != Some(&key) {
                self.hovered_row = Some(key);
                cx.notify();
            }
        } else if self.hovered_row.as_ref() == Some(&key) {
            self.hovered_row = None;
            cx.notify();
        }
    }

    fn is_row_actions_visible(
        &self,
        key: &RowKey,
        menu_open: bool,
        editor_open: bool,
        window: &Window,
    ) -> bool {
        self.hovered_row.as_ref() == Some(key)
            || menu_open
            || editor_open
            || (self.list_focus.is_focused(window)
                && window.last_input_was_keyboard()
                && self.focused_nav.as_ref() == Some(key))
    }

    fn is_row_kb_focused(&self, key: &RowKey, window: &Window) -> bool {
        self.list_focus.is_focused(window)
            && window.last_input_was_keyboard()
            && self.focused_nav.as_ref() == Some(key)
    }

    fn is_rail_kb_focused(&self, key: &RailKey, window: &Window) -> bool {
        self.rail_focus.is_focused(window)
            && window.last_input_was_keyboard()
            && self.focused_rail.as_ref() == Some(key)
    }

    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        common::update_store(cx, false, |s, _| s.filters.sidebar_query.clear());
    }

    fn toggle_expanded(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        cx.notify();
    }

    fn run_nav_action(&mut self, action: NavAction, cx: &mut Context<Self>) {
        match action {
            NavAction::Library(library) => {
                common::update_store(cx, true, |s, _| select_library(s, library));
            }
            NavAction::Paused(record_id) => {
                common::update_store(cx, true, |s, _| {
                    s.update_table_selection(crate::state::SelectionInput::Only(record_id));
                });
            }
            NavAction::App(id) => {
                common::update_store(cx, true, |s, _| select_application(s, id));
            }
            NavAction::Device(id) => {
                common::update_store(cx, true, |s, _| select_device(s, Some(id)));
            }
            NavAction::Domain(filter) => {
                common::update_store(cx, false, |s, _| s.filters.domain = Some(filter));
            }
            NavAction::RestoreDomain(host) => {
                common::update_store(cx, false, |s, _| s.set_domain_hidden(&host, false));
            }
        }
    }

    fn run_rail_action(&mut self, action: RailAction, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            RailAction::TogglePin => {
                common::update_store(cx, false, |s, _| s.toggle_sidebar_pinned());
            }
            RailAction::Library(library) => {
                common::update_store(cx, true, |s, _| select_library(s, library));
            }
            RailAction::Paused(record_id) => {
                common::update_store(cx, true, |s, _| {
                    s.update_table_selection(crate::state::SelectionInput::Only(record_id));
                });
            }
            RailAction::App(id) => {
                common::update_store(cx, true, |s, _| select_application(s, id));
            }
            RailAction::Device(id) => {
                common::update_store(cx, true, |s, _| select_device(s, Some(id)));
            }
            RailAction::OpenDomains => {
                common::update_store(cx, false, |s, _| {
                    if !s.prefs.sidebar_pinned {
                        s.toggle_sidebar_pinned();
                    }
                });
            }
            RailAction::FocusFilter => {
                common::update_store(cx, true, |s, _| {
                    if !s.prefs.sidebar_pinned {
                        s.toggle_sidebar_pinned();
                    }
                });
                self.focus_filter(window, cx);
            }
            RailAction::OpenTls => {
                common::route(
                    UtilityWindowRoute::Settings {
                        section: Some(SettingsSection::Tls),
                    },
                    cx,
                );
            }
        }
    }

    fn on_list_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.nav_entries.is_empty() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let current_idx = self
            .focused_nav
            .as_ref()
            .and_then(|fk| self.nav_entries.iter().position(|e| &e.key == fk));
        match key {
            "down" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(next) = step_index(self.nav_entries.len(), current_idx, true) {
                    self.focused_nav = Some(self.nav_entries[next].key.clone());
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "up" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(next) = step_index(self.nav_entries.len(), current_idx, false) {
                    self.focused_nav = Some(self.nav_entries[next].key.clone());
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "home" => {
                self.focused_nav = Some(self.nav_entries[0].key.clone());
                cx.stop_propagation();
                cx.notify();
            }
            "end" => {
                self.focused_nav = self.nav_entries.last().map(|e| e.key.clone());
                cx.stop_propagation();
                cx.notify();
            }
            "right" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(entry) = current_idx.map(|i| &self.nav_entries[i])
                    && let Some(id) = entry.expand_id.clone()
                    && !self.expanded.contains(&id)
                {
                    self.expanded.insert(id);
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "left" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(entry) = current_idx.map(|i| &self.nav_entries[i])
                    && let Some(id) = entry.expand_id.clone()
                    && self.expanded.remove(&id)
                {
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "enter" | "space" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(action) = current_idx.map(|i| self.nav_entries[i].action.clone()) {
                    cx.stop_propagation();
                    self.run_nav_action(action, cx);
                }
            }
            "f10" if mods.shift => {
                if let Some(target) = current_idx.and_then(|i| self.nav_entries[i].menu.clone()) {
                    cx.stop_propagation();
                    let pos = Point {
                        x: px(self.store.read(cx).prefs.sidebar_width - 16.0),
                        y: px(160.0),
                    };
                    match target {
                        RowMenuTarget::Device { id, name, pinned } => {
                            self.open_device_menu(id, name, pinned, pos, window, cx);
                        }
                        RowMenuTarget::Domain(host) => {
                            self.open_domain_menu(host, pos, window, cx);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn on_rail_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rail_entries.is_empty() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let current_idx = self
            .focused_rail
            .as_ref()
            .and_then(|fk| self.rail_entries.iter().position(|e| &e.key == fk));
        match key {
            "down" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(next) = step_index(self.rail_entries.len(), current_idx, true) {
                    self.focused_rail = Some(self.rail_entries[next].key.clone());
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "up" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(next) = step_index(self.rail_entries.len(), current_idx, false) {
                    self.focused_rail = Some(self.rail_entries[next].key.clone());
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            "home" => {
                self.focused_rail = Some(self.rail_entries[0].key.clone());
                cx.stop_propagation();
                cx.notify();
            }
            "end" => {
                self.focused_rail = self.rail_entries.last().map(|e| e.key.clone());
                cx.stop_propagation();
                cx.notify();
            }
            "enter" | "space" if !mods.platform && !mods.control && !mods.alt => {
                if let Some(action) = current_idx.map(|i| self.rail_entries[i].action.clone()) {
                    cx.stop_propagation();
                    self.run_rail_action(action, window, cx);
                }
            }
            _ => {}
        }
    }

    fn open_editor(
        &mut self,
        device_id: String,
        anchor_y: Option<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self
            .store
            .read(cx)
            .prefs
            .device_labels
            .get(&device_id)
            .cloned();
        let label = existing.unwrap_or(DeviceLabel {
            name: String::new(),
            color: DEFAULT_DEVICE_COLOR.into(),
            icon: DeviceIcon::Auto,
        });
        let placeholder = device_id.clone();
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(label.name.clone())
        });
        name.update(cx, |i, cx| i.focus(window, cx));
        let enter = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.save_editor(false, cx);
            }
        });
        self.editor = Some(DeviceEditor {
            device_id: device_id.clone(),
            name,
            color: label.color,
            icon: label.icon,
            error: None,
            anchor_y,
            _enter: enter,
        });
        common::update_store(cx, true, |s, _| {
            s.overlay = ActiveOverlay::CustomizeDevice { device_id };
        });
        cx.notify();
    }

    fn close_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        common::update_store(cx, true, |s, _| {
            if matches!(&s.overlay, ActiveOverlay::CustomizeDevice { device_id } if device_id == &editor.device_id)
            {
                s.overlay = ActiveOverlay::None;
            }
        });
        cx.notify();
    }

    fn save_editor(&mut self, reset: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let id = editor.device_id.clone();
        if reset {
            common::update_store(cx, true, |s, _| {
                s.prefs.device_labels.remove(&id);
                s.save_prefs();
            });
            self.close_editor(cx);
        } else {
            let name = editor.name.read(cx).value().to_string();
            match device_label_from_editor(&name, &editor.color, editor.icon) {
                Some(label) => {
                    common::update_store(cx, true, |s, _| {
                        s.prefs.device_labels.insert(id, label);
                        s.save_prefs();
                    });
                    self.close_editor(cx);
                }
                None => {
                    editor.error =
                        Some("Use a name up to 80 characters and a #rrggbb color.".into())
                }
            }
        }
        cx.notify();
    }

    fn open_device_menu(
        &mut self,
        device_id: String,
        name: String,
        pinned: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.domain_menu = None;
        self.domain_menu_host = None;
        let weak = cx.entity().downgrade();
        let anchor_y = position.y;
        let id_edit = device_id.clone();
        let id_pin = device_id.clone();
        let name_pin = name.clone();
        let id_delete = device_id.clone();
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let weak_edit = weak.clone();
            let id_edit = id_edit.clone();
            let id_pin = id_pin.clone();
            let name_pin = name_pin.clone();
            let id_delete = id_delete.clone();
            menu.min_w(px(190.))
                .item(
                    PopupMenuItem::new("Customize")
                        .icon(IconName::Pencil)
                        .on_click(move |_, window, cx| {
                            let id = id_edit.clone();
                            let _ = weak_edit.update(cx, |this, cx| {
                                this.open_editor(id, Some(anchor_y), window, cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(if pinned {
                        "Unpin from Favorites"
                    } else {
                        "Pin to Favorites"
                    })
                    .icon(if pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .on_click(move |_, _, cx| {
                        let id = id_pin.clone();
                        let label = name_pin.clone();
                        common::update_store(cx, false, |s, _| {
                            s.toggle_favorite(FavoriteKind::Devices, &id, &label)
                        });
                    }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Delete records")
                        .icon(IconName::Trash)
                        .on_click(move |_, window, cx| {
                            common::confirm_clear_captures(Some(id_delete.clone()), window, cx);
                        }),
                )
        });
        let subscription = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.device_menu = None;
            this.device_menu_id = None;
            cx.notify();
        });
        menu.focus_handle(cx).focus(window, cx);
        self.device_menu = Some((menu, position, subscription));
        self.device_menu_id = Some(device_id);
        cx.notify();
    }

    fn open_domain_menu(
        &mut self,
        host: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.device_menu = None;
        self.device_menu_id = None;
        let (busy, inspected, pinned) = {
            let s = self.store.read(cx);
            (
                s.busy,
                common::host_inspected(&s.snapshot.settings.settings.tls_domains, &host),
                s.prefs.favorites.contains(FavoriteKind::Domains, &host),
            )
        };
        let h = host.clone();
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let (focus, pin, hide, inspect, copy) =
                (h.clone(), h.clone(), h.clone(), h.clone(), h.clone());
            menu.min_w(px(200.))
                .item(
                    PopupMenuItem::new("Focus")
                        .icon(IconName::Crosshair)
                        .on_click(move |_, _, cx| {
                            let host = focus.clone();
                            common::update_store(cx, false, |s, _| {
                                s.filters.domain = Some(DomainFilter { host, path: None })
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(if pinned {
                        "Unpin from Favorites"
                    } else {
                        "Pin to Favorites"
                    })
                    .icon(if pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .on_click(move |_, _, cx| {
                        let host = pin.clone();
                        common::update_store(cx, false, |s, _| {
                            s.toggle_favorite(FavoriteKind::Domains, &host, &host)
                        });
                    }),
                )
                .item(PopupMenuItem::new("Hide").icon(IconName::EyeOff).on_click(
                    move |_, _, cx| {
                        let host = hide.clone();
                        common::update_store(cx, false, |s, _| s.set_domain_hidden(&host, true));
                    },
                ))
                .item(
                    PopupMenuItem::new(if inspected {
                        "SSL inspection on"
                    } else {
                        "Enable SSL inspection"
                    })
                    .icon(IconName::Lock)
                    .disabled(busy || inspected)
                    .on_click(move |_, _, cx| common::enable_tls_inspection(inspect.clone(), cx)),
                )
                .item(
                    PopupMenuItem::new("Copy host")
                        .icon(IconName::Copy)
                        .on_click(move |_, _, cx| {
                            common::copy_text(copy.clone(), &format!("Copied {copy}"), cx);
                        }),
                )
        });
        let subscription = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.domain_menu = None;
            this.domain_menu_host = None;
            common::update_store(cx, true, |s, _| {
                if matches!(s.overlay, ActiveOverlay::DomainMenu { .. }) {
                    s.overlay = ActiveOverlay::None;
                }
            });
            cx.notify();
        });
        menu.focus_handle(cx).focus(window, cx);
        self.domain_menu = Some((menu, position, subscription));
        self.domain_menu_host = Some(host.clone());
        common::update_store(cx, true, |s, _| {
            s.overlay = ActiveOverlay::DomainMenu { host }
        });
        cx.notify();
    }

    // --- row primitives -------------------------------------------------------------------

    fn heading(text: impl Into<SharedString>, palette: &StreamglassPalette) -> gpui_kit::Div {
        div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .mt(px(space::XL))
            .mb(px(space::XS))
            .px(px(space::MD))
            .text_size(px(typography::H3))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.muted.to_hsla())
            .child(text.into().to_uppercase())
    }

    fn collapsible_heading(
        id: &'static str,
        text: &'static str,
        open: bool,
        palette: &StreamglassPalette,
        on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> gpui_kit::Div {
        div()
            .flex()
            .items_center()
            .mt(px(space::XL))
            .mb(px(space::XS))
            .px(px(space::XS))
            .text_size(px(typography::H3))
            .font_weight(FontWeight::SEMIBOLD)
            .child(disclosure_header(
                id,
                text.to_uppercase(),
                open,
                palette,
                on_toggle,
            ))
    }

    /// A collapsible section body that fades in (reduced-motion safe, no sibling shift).
    fn reveal(id: &'static str, rows: Vec<AnyElement>) -> AnyElement {
        fade_in(div().flex().flex_col().children(rows), id, motion::FAST_MS).into_any_element()
    }

    /// `nav-row` (min 28px, radius 7, `--selection` when selected).
    fn nav_row(
        id: impl Into<gpui_kit::ElementId>,
        selected: bool,
        kb_focused: bool,
        aria_label: impl Into<SharedString>,
        palette: &StreamglassPalette,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        div()
            .id(id)
            .role(Role::TreeItem)
            .aria_label(aria_label)
            .aria_selected(selected)
            .relative()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .min_h(px(metrics::NAV_ROW_MIN_HEIGHT))
            // 7 + the 1px transparent border below = 8, so icons align with section headings.
            // The border is always present so the drag-over highlight does not nudge the row.
            .px(px(space::MD - 1.0))
            .border_1()
            .border_color(Color::TRANSPARENT.to_hsla())
            .rounded(px(radii::SELECTED_ROW))
            .cursor_pointer()
            .text_color(
                if selected {
                    palette.selection_text
                } else {
                    palette.text_secondary
                }
                .to_hsla(),
            )
            .when_else(
                selected,
                |el| el.bg(palette.selection.to_hsla()),
                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
            )
            .when(kb_focused, |el| el.shadow(focus_ring_inset_shadow(palette)))
    }

    fn count(value: usize, selected: bool, palette: &StreamglassPalette) -> impl IntoElement {
        div()
            .ml_auto()
            .flex_none()
            .text_size(px(typography::BADGE))
            .text_color(
                if selected {
                    palette.selection_muted
                } else {
                    palette.muted
                }
                .to_hsla(),
            )
            .child(SharedString::from(value.to_string()))
    }

    fn row_action(
        id: impl Into<gpui_kit::ElementId>,
        glyph: IconName,
        label: impl Into<SharedString>,
        active: bool,
        selected: bool,
        palette: &StreamglassPalette,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        let label: SharedString = label.into();
        let hover_bg = if selected {
            palette.selection_hover
        } else {
            palette.hover
        }
        .to_hsla();
        let fg = if active {
            if selected {
                palette.selection_icon
            } else {
                palette.accent
            }
        } else if selected {
            palette.selection_text
        } else {
            palette.text_secondary
        };
        focusable_button_inset(
            div()
                .id(id)
                .aria_label(label.clone())
                .size(px(metrics::ROW_ACTION_SIZE))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(px(radii::BUTTON))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .tooltip_text(label)
                .on_click(move |event, window, cx| {
                    cx.stop_propagation();
                    on_click(event, window, cx)
                })
                .child(icon(glyph, metrics::ICON_SM, fg)),
            palette,
        )
    }

    /// Puts a row's last button in the count column: the glyph is centred on a one-digit count
    /// instead of sitting left of it, and the button keeps a 1px gap to the row edge. The slot is
    /// as wide as the count's, so the name does not re-truncate on hover.
    fn trailing_action(action: impl IntoElement) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .justify_end()
            .min_w(px(metrics::ROW_ACTION_SIZE))
            .child(div().flex_none().mr(px(1.0 - space::MD)).child(action))
    }

    fn note(text: &'static str, palette: &StreamglassPalette) -> impl IntoElement {
        div()
            .px(px(space::MD))
            .py(px(space::XS))
            .text_size(px(typography::BADGE))
            .text_color(palette.muted.to_hsla())
            .child(SharedString::from(text))
    }

    // --- sections -------------------------------------------------------------------------

    fn render_library(
        &self,
        palette: &StreamglassPalette,
        window: &Window,
        nav: &mut Vec<NavEntry>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let s = self.store.read(cx);
        let (all, sse, pinned, saved) = s.library_counts();
        let f = &s.filters;
        let rows = [
            (
                Library::All,
                IconName::Globe,
                all,
                f.library == Library::All && f.application.is_none() && f.device.is_none(),
            ),
            (
                Library::Sse,
                IconName::Radio,
                sse,
                f.library == Library::Sse,
            ),
            (
                Library::Pinned,
                IconName::Pin,
                pinned,
                f.library == Library::Pinned,
            ),
            (
                Library::Saved,
                IconName::Bookmark,
                saved,
                f.library == Library::Saved,
            ),
        ];
        // Padding, not margin: GPUI measures scroll height from the first child's top edge, so a top
        // margin on the first heading would make the end of the sidebar unreachable.
        let mut out = vec![
            Self::heading("Library", palette)
                .mt(px(0.0))
                .pt(px(space::XL))
                .into_any_element(),
        ];
        let drop_accent = palette.accent.to_hsla();
        let drop_bg = palette.selection.to_hsla();
        for (library, glyph, count, selected) in rows {
            let row_key = RowKey::Library(library as usize);
            let kb_focused = self.is_row_kb_focused(&row_key, window);
            nav.push(NavEntry {
                key: row_key.clone(),
                action: NavAction::Library(library),
                expand_id: None,
                menu: None,
            });
            let can_drop = matches!(library, Library::Pinned | Library::Saved);
            out.push(
                Self::nav_row(
                    ("library", library as usize),
                    selected,
                    kb_focused,
                    library.label(),
                    palette,
                )
                .when(can_drop, |el| {
                    el.drag_over::<common::DraggedCaptures>(move |style, _, _, _| {
                        style.bg(drop_bg).border_1().border_color(drop_accent)
                    })
                    .on_drop(move |drag: &common::DraggedCaptures, _, cx| match library {
                        Library::Pinned => common::set_pinned(drag.ids.clone(), true, cx),
                        Library::Saved => common::set_saved(drag.ids.clone(), true, cx),
                        _ => {}
                    })
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_nav = Some(row_key.clone());
                    common::update_store(cx, true, |s, _| select_library(s, library));
                }))
                .child(icon(
                    glyph,
                    metrics::ICON_LG,
                    if selected {
                        palette.selection_icon
                    } else {
                        palette.text_secondary
                    },
                ))
                .child(SharedString::from(library.label()))
                .child(Self::count(count, selected, palette))
                .into_any_element(),
            );
        }
        let pending = self.store.read(cx).snapshot.pending.clone();
        if !pending.is_empty() {
            let focused_id = self.store.read(cx).selection.focused_id.clone();
            out.push(
                Self::heading("Paused", palette)
                    .child(
                        div()
                            .text_color(palette.q_warn.to_hsla())
                            .child(SharedString::from(pending.len().to_string())),
                    )
                    .into_any_element(),
            );
            for gate in pending {
                let record_id = gate.record_id.clone();
                let selected = focused_id.as_deref() == Some(record_id.as_str());
                let url = gate
                    .url
                    .clone()
                    .or_else(|| {
                        gate.value
                            .get("url")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| format!("Flow {}", gate.record_id));
                let row_key = RowKey::Paused(gate.token.clone());
                let kb_focused = self.is_row_kb_focused(&row_key, window);
                nav.push(NavEntry {
                    key: row_key.clone(),
                    action: NavAction::Paused(record_id.clone()),
                    expand_id: None,
                    menu: None,
                });
                out.push(
                    Self::nav_row(
                        SharedString::from(format!("paused-{}", gate.token)),
                        selected,
                        kb_focused,
                        url.clone(),
                        palette,
                    )
                    .tooltip_text(url.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.focused_nav = Some(row_key.clone());
                        let id = record_id.clone();
                        common::update_store(cx, true, |s, _| {
                            s.update_table_selection(crate::state::SelectionInput::Only(id));
                        });
                    }))
                    .child(icon(
                        IconName::Pause,
                        metrics::ICON_LG,
                        if selected {
                            palette.selection_post
                        } else {
                            palette.q_warn
                        },
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(url)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(typography::BADGE))
                            .text_color(
                                if selected {
                                    palette.selection_muted
                                } else {
                                    palette.muted
                                }
                                .to_hsla(),
                            )
                            .child(SharedString::from(gate.stage)),
                    )
                    .into_any_element(),
                );
            }
        }
        out
    }

    fn render_favorites(
        &mut self,
        palette: &StreamglassPalette,
        window: &Window,
        nav: &mut Vec<NavEntry>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let (
            fav,
            query,
            apps,
            devices,
            selected_device,
            selected_app,
            selected_domain,
            device_labels,
            device_names,
            tls_domains,
        ) = {
            let s = self.store.read(cx);
            let fav = &s.prefs.favorites;
            if fav.is_empty() {
                return Vec::new();
            }
            let device_names: Vec<(String, String)> = fav
                .devices
                .iter()
                .map(|id| (id.clone(), s.device_display_name(id)))
                .collect();
            (
                fav.clone(),
                s.filters.sidebar_query.clone(),
                s.applications_rc(),
                s.devices_rc(),
                s.filters.device.clone(),
                s.filters.application.clone(),
                s.filters.domain.clone(),
                s.prefs.device_labels.clone(),
                device_names,
                s.snapshot.settings.settings.tls_domains.clone(),
            )
        };
        let mut out = vec![Self::heading("Favorites", palette).into_any_element()];
        for app in fav
            .apps
            .iter()
            .filter(|a| matches_sidebar(&query, &[&a.name]))
        {
            let live = apps.iter().find(|a| a.id == app.id);
            let selected = selected_app.as_deref() == Some(app.id.as_str());
            let row_key = RowKey::FavApp(app.id.clone());
            let show_actions = self.is_row_actions_visible(&row_key, false, false, window);
            let kb_focused = self.is_row_kb_focused(&row_key, window);
            nav.push(NavEntry {
                key: row_key.clone(),
                action: NavAction::App(app.id.clone()),
                expand_id: None,
                menu: None,
            });
            let (id, name) = (app.id.clone(), app.name.clone());
            let (unpin_id, unpin_name) = (app.id.clone(), app.name.clone());
            let hover_key = row_key.clone();
            out.push(
                Self::nav_row(
                    SharedString::from(format!("fav-app-{}", app.id)),
                    selected,
                    kb_focused,
                    name.clone(),
                    palette,
                )
                .tooltip_text(name.clone())
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.set_hovered_row(hover_key.clone(), *hovered, cx);
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_nav = Some(row_key.clone());
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_application(s, id));
                }))
                .child(app_icon(
                    &mut self.app_icon_cache,
                    &name,
                    &app.id,
                    live.and_then(|a| a.icon.as_deref()),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(name.clone())),
                )
                .when(show_actions, |el| {
                    el.child(Self::trailing_action(Self::row_action(
                        SharedString::from(format!("fav-app-unpin-{}", app.id)),
                        IconName::PinOff,
                        format!("Unpin {name}"),
                        false,
                        selected,
                        palette,
                        move |_, _, cx| {
                            common::update_store(cx, false, |s, _| {
                                s.toggle_favorite(FavoriteKind::Apps, &unpin_id, &unpin_name)
                            })
                        },
                    )))
                })
                .into_any_element(),
            );
        }
        for (id, name) in &device_names {
            if !matches_sidebar(&query, &[name, id]) {
                continue;
            }
            let label = device_labels.get(id);
            let platform = devices
                .iter()
                .find(|d| &d.id == id)
                .map(|d| d.platform.as_str())
                .unwrap_or("generic");
            let selected = selected_device.as_deref() == Some(id.as_str());
            let tint = label
                .map(|l| resolve_device_tint(&l.color, palette))
                .unwrap_or(if selected {
                    palette.selection_icon
                } else {
                    palette.text_secondary
                });
            let row_key = RowKey::FavDevice(id.clone());
            let show_actions = self.is_row_actions_visible(&row_key, false, false, window);
            let kb_focused = self.is_row_kb_focused(&row_key, window);
            nav.push(NavEntry {
                key: row_key.clone(),
                action: NavAction::Device(id.clone()),
                expand_id: None,
                menu: None,
            });
            let (select_id, unpin_id, unpin_name) = (id.clone(), id.clone(), name.clone());
            let hover_key = row_key.clone();
            out.push(
                Self::nav_row(
                    SharedString::from(format!("fav-device-{id}")),
                    selected,
                    kb_focused,
                    name.clone(),
                    palette,
                )
                .tooltip_text(name.clone())
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.set_hovered_row(hover_key.clone(), *hovered, cx);
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_nav = Some(row_key.clone());
                    let id = select_id.clone();
                    common::update_store(cx, true, |s, _| select_device(s, Some(id)));
                }))
                .child(icon(
                    device_icon(label.map(|l| l.icon), platform),
                    metrics::ICON_LG,
                    tint,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(name.clone())),
                )
                .when(show_actions, |el| {
                    el.child(Self::trailing_action(Self::row_action(
                        SharedString::from(format!("fav-device-unpin-{id}")),
                        IconName::PinOff,
                        format!("Unpin {name}"),
                        false,
                        selected,
                        palette,
                        move |_, _, cx| {
                            common::update_store(cx, false, |s, _| {
                                s.toggle_favorite(FavoriteKind::Devices, &unpin_id, &unpin_name)
                            })
                        },
                    )))
                })
                .into_any_element(),
            );
        }
        for host in fav.domains.iter().filter(|h| matches_sidebar(&query, &[h])) {
            let selected = selected_domain
                .as_ref()
                .is_some_and(|d| &d.host == host && d.path.is_none());
            let inspected = common::host_inspected(&tls_domains, host);
            let row_key = RowKey::FavDomain(host.clone());
            let show_actions = self.is_row_actions_visible(&row_key, false, false, window);
            let kb_focused = self.is_row_kb_focused(&row_key, window);
            nav.push(NavEntry {
                key: row_key.clone(),
                action: NavAction::Domain(DomainFilter {
                    host: host.clone(),
                    path: None,
                }),
                expand_id: None,
                menu: None,
            });
            let (select_host, unpin_host) = (host.clone(), host.clone());
            let hover_key = row_key.clone();
            out.push(
                Self::nav_row(
                    SharedString::from(format!("fav-domain-{host}")),
                    selected,
                    kb_focused,
                    host.clone(),
                    palette,
                )
                .tooltip_text(if inspected {
                    format!("{host} · {ON_ALLOWLIST}")
                } else {
                    host.clone()
                })
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.set_hovered_row(hover_key.clone(), *hovered, cx);
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_nav = Some(row_key.clone());
                    let host = select_host.clone();
                    common::update_store(cx, false, |s, _| {
                        s.filters.domain = Some(DomainFilter { host, path: None })
                    });
                }))
                .child(icon(
                    IconName::Globe,
                    metrics::ICON_LG,
                    if selected {
                        palette.selection_icon
                    } else {
                        palette.text_secondary
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(host.clone())),
                )
                .when(inspected, |el| {
                    el.relative().child(allowlist_dot(selected, palette))
                })
                .when(show_actions, |el| {
                    el.child(Self::trailing_action(Self::row_action(
                        SharedString::from(format!("fav-domain-unpin-{host}")),
                        IconName::PinOff,
                        format!("Unpin {host}"),
                        false,
                        selected,
                        palette,
                        move |_, _, cx| {
                            common::update_store(cx, false, |s, _| {
                                s.toggle_favorite(FavoriteKind::Domains, &unpin_host, &unpin_host)
                            })
                        },
                    )))
                })
                .into_any_element(),
            );
        }
        out
    }

    fn render_applications(
        &mut self,
        palette: &StreamglassPalette,
        window: &Window,
        nav: &mut Vec<NavEntry>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let open = !self.store.read(cx).prefs.sidebar_sections.applications;
        let mut out = vec![
            Self::collapsible_heading("apps-heading", "Applications", open, palette, |_, _, cx| {
                common::update_store(cx, false, |s, _| {
                    s.prefs.sidebar_sections.applications = !s.prefs.sidebar_sections.applications;
                    s.save_prefs();
                })
            })
            .into_any_element(),
        ];
        if !open {
            return out;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        let (apps, query, selected_app, favorites) = {
            let s = self.store.read(cx);
            (
                s.applications_rc(),
                s.filters.sidebar_query.clone(),
                s.filters.application.clone(),
                s.prefs.favorites.clone(),
            )
        };
        for app in apps.iter().filter(|a| matches_sidebar(&query, &[&a.name])) {
            let selected = selected_app.as_deref() == Some(app.id.as_str());
            let pinned = favorites.contains(FavoriteKind::Apps, &app.id);
            let row_key = RowKey::App(app.id.clone());
            let show_actions = self.is_row_actions_visible(&row_key, false, false, window);
            let kb_focused = self.is_row_kb_focused(&row_key, window);
            nav.push(NavEntry {
                key: row_key.clone(),
                action: NavAction::App(app.id.clone()),
                expand_id: None,
                menu: None,
            });
            let (id, pin_id, pin_name) = (app.id.clone(), app.id.clone(), app.name.clone());
            let hover_key = row_key.clone();
            rows.push(
                Self::nav_row(
                    SharedString::from(format!("app-{}", app.id)),
                    selected,
                    kb_focused,
                    app.name.clone(),
                    palette,
                )
                .tooltip_text(app.name.clone())
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.set_hovered_row(hover_key.clone(), *hovered, cx);
                }))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_nav = Some(row_key.clone());
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_application(s, id));
                }))
                .child(app_icon(
                    &mut self.app_icon_cache,
                    &app.name,
                    &app.id,
                    app.icon.as_deref(),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(app.name.clone())),
                )
                .when_else(
                    show_actions,
                    |el| {
                        el.child(Self::trailing_action(Self::row_action(
                            SharedString::from(format!("app-pin-{}", app.id)),
                            IconName::Pin,
                            if pinned {
                                format!("Unpin {}", app.name)
                            } else {
                                format!("Pin {} to Favorites", app.name)
                            },
                            pinned,
                            selected,
                            palette,
                            move |_, _, cx| {
                                common::update_store(cx, false, |s, _| {
                                    s.toggle_favorite(FavoriteKind::Apps, &pin_id, &pin_name)
                                })
                            },
                        )))
                    },
                    |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_end()
                                .gap(px(space::XS))
                                .min_w(px(metrics::ROW_ACTION_SIZE))
                                .when(pinned, |el| {
                                    el.child(icon(
                                        IconName::Pin,
                                        metrics::ICON_SM,
                                        if selected {
                                            palette.selection_icon
                                        } else {
                                            palette.accent
                                        },
                                    ))
                                })
                                .child(Self::count(app.count, selected, palette)),
                        )
                    },
                )
                .into_any_element(),
            );
        }
        if apps.is_empty() {
            rows.push(Self::note("No apps yet.", palette).into_any_element());
        } else if rows.is_empty() {
            rows.push(Self::note("No matching apps.", palette).into_any_element());
        }
        out.push(Self::reveal("sidebar-apps-body", rows));
        out
    }

    fn render_device_editor(
        &self,
        editor: &DeviceEditor,
        sidebar_width: f32,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let field_label = |text: &'static str| {
            div()
                .text_size(px(typography::BADGE))
                .text_color(palette.muted.to_hsla())
                .child(SharedString::from(text))
        };
        let card = div()
            .w(px(DEVICE_EDITOR_WIDTH))
            .min_w_0()
            .overflow_hidden()
            .p(px(space::MD))
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .rounded(px(radii::CALLOUT))
            .border_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.raised.to_hsla())
            .shadow(menu_shadow(palette.menu_shadow))
            .text_size(px(typography::BADGE))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text.to_hsla())
                    .child(SharedString::from("Customize device")),
            )
            .child(
                div()
                    .min_w_0()
                    .text_color(palette.muted.to_hsla())
                    .truncate()
                    .child(SharedString::from(editor.device_id.clone())),
            )
            .child(field_label("Name"))
            .child(
                div()
                    .h(px(metrics::CONTROL_MD))
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .px(px(space::SM))
                    .flex()
                    .items_center()
                    .rounded(px(radii::INPUT))
                    .border_1()
                    .border_color(palette.control_border.to_hsla())
                    .bg(palette.input.to_hsla())
                    .child(Input::new(&editor.name).appearance(false).small()),
            )
            .child(field_label("Color"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .min_w_0()
                    .gap(px(space::SM))
                    .children(DEVICE_SWATCHES.into_iter().enumerate().map(
                        |(ix, (dark_hex, light_hex, label))| {
                            let selected = editor.color.eq_ignore_ascii_case(dark_hex);
                            let display_hex = if palette.mode.is_dark() {
                                dark_hex
                            } else {
                                light_hex
                            };
                            let color = Color::parse(display_hex).unwrap_or(palette.accent);
                            let hover_border = palette.text_secondary.to_hsla();
                            focusable_button(
                                div()
                                    .id(("device-swatch", ix))
                                    .aria_label(format!("{label} color"))
                                    .aria_selected(selected)
                                    .flex_none()
                                    .size(px(20.))
                                    .rounded_full()
                                    .cursor_pointer()
                                    .tooltip_text(label)
                                    .when(!selected, |el| {
                                        el.hover(move |s| s.border_color(hover_border))
                                    })
                                    .bg(color.to_hsla())
                                    .border_2()
                                    .border_color(
                                        if selected {
                                            palette.text
                                        } else {
                                            Color::TRANSPARENT
                                        }
                                        .to_hsla(),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(editor) = this.editor.as_mut() {
                                            editor.color = dark_hex.to_string();
                                        }
                                        cx.notify();
                                    })),
                                palette,
                            )
                        },
                    )),
            )
            .child(field_label("Icon"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .min_w_0()
                    .gap(px(space::XS))
                    .children(DeviceIcon::ALL.into_iter().map(|choice| {
                        let selected = editor.icon == choice;
                        let text = match choice {
                            DeviceIcon::Auto => "Automatic",
                            DeviceIcon::Generic => "Generic",
                            other => other.label(),
                        };
                        focusable_button(
                            div()
                                .id(("device-icon", choice as usize))
                                .aria_label(choice.label())
                                .aria_selected(selected)
                                .flex_none()
                                .whitespace_nowrap()
                                .px(px(space::MD))
                                .py(px(space::XXS))
                                .rounded_full()
                                .cursor_pointer()
                                .tooltip_text(choice.label())
                                .when_else(
                                    selected,
                                    |el| {
                                        el.bg(palette.selection.to_hsla())
                                            .text_color(palette.selection_text.to_hsla())
                                    },
                                    |el| {
                                        el.text_color(palette.text_secondary.to_hsla())
                                            .hover(|s| s.bg(palette.hover.to_hsla()))
                                    },
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(editor) = this.editor.as_mut() {
                                        editor.icon = choice;
                                    }
                                    cx.notify();
                                }))
                                .child(SharedString::from(text)),
                            palette,
                        )
                    })),
            )
            .child(
                div()
                    .min_w_0()
                    .text_size(px(typography::BADGE))
                    .text_color(palette.muted.to_hsla())
                    .child(SharedString::from(
                        "Saved locally on this Mac for this device.",
                    )),
            )
            .when_some(editor.error.clone(), |el, error| {
                el.child(
                    div()
                        .min_w_0()
                        .text_color(palette.danger.to_hsla())
                        .child(SharedString::from(error)),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::XS))
                    .w_full()
                    .min_w_0()
                    .child(
                        text_button("device-save", "Save label", true, palette)
                            .w_full()
                            .on_click(cx.listener(|this, _, _, cx| this.save_editor(false, cx))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(space::XS))
                            .w_full()
                            .min_w_0()
                            .child(
                                text_button("device-reset", "Reset", false, palette)
                                    .flex_1()
                                    .min_w(px(56.))
                                    .tooltip_text("Remove this device's custom label")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.save_editor(true, cx)),
                                    ),
                            )
                            .child(
                                text_button("device-cancel", "Cancel", false, palette)
                                    .flex_1()
                                    .min_w(px(56.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_editor(cx);
                                    })),
                            ),
                    ),
            );
        let anchor = Point {
            x: px(sidebar_width + space::SM),
            y: editor.anchor_y.unwrap_or_else(|| px(220.)),
        };
        deferred(
            anchored()
                .position(anchor)
                .snap_to_window_with_margin(px(metrics::CONTEXT_MENU_VIEWPORT_MARGIN))
                .child(
                    div()
                        .id("device-editor")
                        .occlude()
                        .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                            if event.keystroke.key == "escape" {
                                this.close_editor(cx);
                                cx.stop_propagation();
                            }
                        }))
                        .on_mouse_down_out(
                            cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_editor(cx)),
                        )
                        .child(fade_slide_right(
                            card,
                            SharedString::from(format!("device-editor-{}", editor.device_id)),
                            motion::MENU_SLIDE_PX,
                            motion::MENU_IN_MS,
                        )),
                ),
        )
        .with_priority(2)
        .into_any_element()
    }

    fn render_devices(
        &self,
        palette: &StreamglassPalette,
        window: &Window,
        nav: &mut Vec<NavEntry>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let open = !self.store.read(cx).prefs.sidebar_sections.devices;
        let mut out = vec![
            div()
                .flex()
                .items_center()
                .pr(px(space::MD))
                .child(
                    Self::collapsible_heading(
                        "devices-heading",
                        "Devices",
                        open,
                        palette,
                        |_, _, cx| {
                            common::update_store(cx, false, |s, _| {
                                s.prefs.sidebar_sections.devices =
                                    !s.prefs.sidebar_sections.devices;
                                s.save_prefs();
                            })
                        },
                    )
                    .flex_1(),
                )
                // Optically centers the 22px action on the heading text (mt 16).
                .child(
                    div()
                        .mt(px(space::LG))
                        .child(Self::trailing_action(Self::row_action(
                            "connect-device",
                            IconName::Plus,
                            "Connect a device",
                            false,
                            false,
                            palette,
                            |_, window, cx| window.dispatch_action(Box::new(OpenConnectDevice), cx),
                        ))),
                )
                .into_any_element(),
        ];
        if !open {
            return out;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        let (devices, device_display_names, query, selected_device, labels, favorites) = {
            let s = self.store.read(cx);
            let devices = s.devices_rc();
            let names: Vec<String> = devices
                .iter()
                .map(|d| s.device_display_name(&d.id))
                .collect();
            (
                devices,
                names,
                s.filters.sidebar_query.clone(),
                s.filters.device.clone(),
                s.prefs.device_labels.clone(),
                s.prefs.favorites.clone(),
            )
        };
        let mut shown_devices = 0usize;
        for (device, name) in devices.iter().zip(device_display_names) {
            if !matches_sidebar(&query, &[&name, &device.id]) {
                continue;
            }
            shown_devices += 1;
            let label = labels.get(&device.id);
            let selected = selected_device.as_deref() == Some(device.id.as_str());
            let tint = label
                .map(|l| resolve_device_tint(&l.color, palette))
                .unwrap_or(if selected {
                    palette.selection_icon
                } else {
                    palette.text_secondary
                });
            let pinned = favorites.contains(FavoriteKind::Devices, &device.id);
            let menu_open = self.device_menu_id.as_deref() == Some(device.id.as_str());
            let editor_open = self
                .editor
                .as_ref()
                .is_some_and(|e| e.device_id == device.id);
            let row_key = RowKey::Device(device.id.clone());
            let show_actions =
                self.is_row_actions_visible(&row_key, menu_open, editor_open, window);
            let kb_focused = self.is_row_kb_focused(&row_key, window);
            nav.push(NavEntry {
                key: row_key.clone(),
                action: NavAction::Device(device.id.clone()),
                expand_id: None,
                menu: Some(RowMenuTarget::Device {
                    id: device.id.clone(),
                    name: name.clone(),
                    pinned,
                }),
            });
            let (select_id, pin_id, pin_name, menu_id, menu_name, ctx_id, ctx_name) = (
                device.id.clone(),
                device.id.clone(),
                name.clone(),
                device.id.clone(),
                name.clone(),
                device.id.clone(),
                name.clone(),
            );
            let differs = name != device.id && !crate::state::is_loopback_device_id(&device.id);
            let effective_platform = if (device.platform.is_empty() || device.platform == "generic")
                && crate::state::is_loopback_device_id(&device.id)
            {
                "mac"
            } else {
                device.platform.as_str()
            };
            let hover_key = row_key.clone();
            rows.push(
                Self::nav_row(
                    SharedString::from(format!("device-{}", device.id)),
                    selected,
                    kb_focused,
                    name.clone(),
                    palette,
                )
                .tooltip_text(format!(
                    "{name}{}",
                    if differs {
                        format!(" · {}", device.id)
                    } else {
                        String::new()
                    }
                ))
                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                    this.set_hovered_row(hover_key.clone(), *hovered, cx);
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.open_device_menu(
                            ctx_id.clone(),
                            ctx_name.clone(),
                            pinned,
                            event.position,
                            window,
                            cx,
                        );
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_nav = Some(row_key.clone());
                    let id = select_id.clone();
                    common::update_store(cx, true, |s, _| select_device(s, Some(id)));
                }))
                .child(icon(
                    device_icon(label.map(|l| l.icon), effective_platform),
                    metrics::ICON_LG,
                    tint,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(name.clone())),
                )
                .when_else(
                    show_actions,
                    |el| {
                        el.child(Self::trailing_action(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(space::XXS))
                                .child(Self::row_action(
                                    SharedString::from(format!("device-pin-{}", device.id)),
                                    IconName::Pin,
                                    if pinned {
                                        format!("Unpin {name}")
                                    } else {
                                        format!("Pin {name} to Favorites")
                                    },
                                    pinned,
                                    selected,
                                    palette,
                                    move |_, _, cx| {
                                        common::update_store(cx, false, |s, _| {
                                            s.toggle_favorite(
                                                FavoriteKind::Devices,
                                                &pin_id,
                                                &pin_name,
                                            )
                                        })
                                    },
                                ))
                                .child(Self::row_action(
                                    SharedString::from(format!("device-actions-{}", device.id)),
                                    IconName::Ellipsis,
                                    format!("More actions for {name}"),
                                    menu_open || editor_open,
                                    selected,
                                    palette,
                                    cx.listener(move |this, event: &ClickEvent, window, cx| {
                                        this.open_device_menu(
                                            menu_id.clone(),
                                            menu_name.clone(),
                                            pinned,
                                            event.position(),
                                            window,
                                            cx,
                                        )
                                    }),
                                )),
                        ))
                    },
                    |el| {
                        el.when(pinned, |el| {
                            el.child(icon(
                                IconName::Pin,
                                metrics::ICON_SM,
                                if selected {
                                    palette.selection_icon
                                } else {
                                    palette.accent
                                },
                            ))
                        })
                    },
                )
                .into_any_element(),
            );
        }
        if devices.is_empty() {
            rows.push(Self::note("No devices yet.", palette).into_any_element());
        } else if shown_devices == 0 {
            rows.push(Self::note("No matching devices.", palette).into_any_element());
        }
        rows.push(
            focusable_button_inset(
                div()
                    .id("connect-device-button")
                    .aria_label("Connect device")
                    .w_full()
                    .mt(px(space::XS))
                    .h(px(metrics::CONTROL_MD))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(space::SM))
                    .rounded(px(radii::SELECTED_ROW))
                    .border_1()
                    .border_color(palette.line.to_hsla())
                    .cursor_pointer()
                    .text_size(px(typography::BADGE))
                    .text_color(palette.text_secondary.to_hsla())
                    .hover(|s| s.bg(palette.hover.to_hsla()))
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(OpenConnectDevice), cx)
                    })
                    .child(icon(
                        IconName::Plus,
                        metrics::ICON_MD,
                        palette.text_secondary,
                    ))
                    .child(SharedString::from("Connect device")),
                palette,
            )
            .into_any_element(),
        );
        out.push(Self::reveal("sidebar-devices-body", rows));
        out
    }

    fn render_domains(
        &self,
        palette: &StreamglassPalette,
        window: &mut Window,
        nav: &mut Vec<NavEntry>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let collapsed = self.domains_collapsed;
        let mut out = vec![
            Self::collapsible_heading(
                "domains-heading",
                "Domains",
                !collapsed,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.domains_collapsed = !this.domains_collapsed;
                    cx.notify();
                }),
            )
            .into_any_element(),
        ];
        if collapsed {
            return out;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        let (tree_empty, visible, hidden, active, domains) = {
            let s = self.store.read(cx);
            let (tree_empty, visible) = s.cached_domain_tree();
            let mut hidden: Vec<String> = s.prefs.hidden_domains.clone();
            hidden.sort();
            (
                tree_empty,
                visible,
                hidden,
                s.filters.domain.clone(),
                s.snapshot.settings.settings.tls_domains.clone(),
            )
        };
        for (level, node, more) in visible_domain_rows(&visible, &self.expanded) {
            let indent = 4. + level as f32 * 12.;
            let Some(node) = node else {
                rows.push(
                    div()
                        .pl(px(18. + indent))
                        .py(px(space::XXS))
                        .text_size(px(typography::BADGE))
                        .text_color(palette.muted.to_hsla())
                        .child(SharedString::from(format!("+{more} more paths")))
                        .into_any_element(),
                );
                continue;
            };
            let id = domain_node_id(node);
            let is_host = node.path.is_none();
            let can_expand = !node.children.is_empty();
            let is_open = self.expanded.contains(&id);
            let selected = domain_row_active(active.as_ref(), node);
            let inspected = is_host && common::host_inspected(&domains, &node.host);
            let menu_open = is_host && self.domain_menu_host.as_deref() == Some(node.host.as_str());
            let row_key = RowKey::Domain(id.clone());
            let show_actions =
                is_host && self.is_row_actions_visible(&row_key, menu_open, false, window);
            let kb_focused = self.is_row_kb_focused(&row_key, window);
            let filter = node.filter();
            nav.push(NavEntry {
                key: row_key.clone(),
                action: NavAction::Domain(filter.clone()),
                expand_id: can_expand.then(|| id.clone()),
                menu: is_host.then(|| RowMenuTarget::Domain(node.host.clone())),
            });
            let toggle_id = id.clone();
            let menu_host = node.host.clone();
            let ctx_host = node.host.clone();
            let hover_key = row_key.clone();
            let twisty_color = if selected {
                palette.selection_muted
            } else {
                palette.muted
            };
            let twisty_chevron = can_expand.then(|| {
                rotating_chevron(
                    SharedString::from(format!("domain-chevron-{id}")),
                    is_open,
                    metrics::ICON_SM,
                    twisty_color,
                    window,
                    cx,
                )
            });
            rows.push(
                div()
                    .id(SharedString::from(format!("domain-{id}")))
                    .role(Role::TreeItem)
                    .aria_label(if inspected {
                        format!("{}, {ON_ALLOWLIST}", node.label)
                    } else {
                        node.label.clone()
                    })
                    .aria_selected(selected)
                    .aria_level(level + 1)
                    .relative()
                    .when(inspected, |el| el.child(allowlist_dot(selected, palette)))
                    .when(can_expand, |el| el.aria_expanded(is_open))
                    .flex()
                    .items_center()
                    .gap(px(space::XXS))
                    .min_h(px(metrics::DOMAIN_NODE_MIN_HEIGHT))
                    .pl(px(indent))
                    .pr(px(space::MD))
                    .rounded(px(radii::DOMAIN_NODE))
                    .cursor_pointer()
                    .text_size(px(typography::TOOLBAR_LABEL))
                    .text_color(
                        if selected {
                            palette.selection_text
                        } else {
                            palette.text_secondary
                        }
                        .to_hsla(),
                    )
                    .when_else(
                        selected,
                        |el| el.bg(palette.selection.to_hsla()),
                        |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
                    )
                    .when(kb_focused, |el| el.shadow(focus_ring_inset_shadow(palette)))
                    .tooltip_text(format!(
                        "{} · {} request{}{}",
                        id,
                        node.count,
                        if node.count == 1 { "" } else { "s" },
                        if inspected {
                            format!(" · {ON_ALLOWLIST}")
                        } else if is_host && node.encrypted.unwrap_or(0) > 0 {
                            " · encrypted, not on TLS allowlist".to_string()
                        } else {
                            String::new()
                        }
                    ))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.set_hovered_row(hover_key.clone(), *hovered, cx);
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.focused_nav = Some(row_key.clone());
                        let filter = filter.clone();
                        common::update_store(cx, false, |s, _| s.filters.domain = Some(filter));
                    }))
                    .when(is_host, |el| {
                        el.on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                this.open_domain_menu(ctx_host.clone(), event.position, window, cx)
                            }),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("twisty-{id}")))
                            .size(px(16.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .when(can_expand, |el| {
                                el.cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_expanded(toggle_id.clone(), cx)
                                    }))
                            })
                            .children(twisty_chevron),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(node.label.clone())),
                            ),
                    )
                    .when_else(
                        show_actions,
                        |el| {
                            el.child(Self::trailing_action(Self::row_action(
                                SharedString::from(format!("domain-actions-{id}")),
                                IconName::EllipsisVertical,
                                "More actions",
                                menu_open,
                                selected,
                                palette,
                                cx.listener(move |this, event: &ClickEvent, window, cx| {
                                    this.open_domain_menu(
                                        menu_host.clone(),
                                        event.position(),
                                        window,
                                        cx,
                                    )
                                }),
                            )))
                        },
                        |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_none()
                                    .justify_end()
                                    .min_w(px(metrics::ROW_ACTION_SIZE))
                                    .child(Self::count(node.count, selected, palette)),
                            )
                        },
                    )
                    .into_any_element(),
            );
        }
        if let Some(note) = domain_tree_note(tree_empty, visible.is_empty(), hidden.len()) {
            rows.push(Self::note(note, palette).into_any_element());
        }
        if !hidden.is_empty() {
            rows.push(
                div()
                    .mt(px(space::MD))
                    .mx(px(space::XS))
                    .pt(px(space::SM))
                    .border_t_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .text_size(px(typography::BADGE))
                    .text_color(palette.muted.to_hsla())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .px(px(space::XS))
                            .child(div().flex_1().child(SharedString::from(format!(
                                "Hidden domains · {}",
                                hidden.len()
                            ))))
                            .child(focusable_button_inset(
                                div()
                                    .id("restore-all-domains")
                                    .aria_label("Restore all hidden domains")
                                    .px(px(space::XS))
                                    .py(px(space::XXS))
                                    .rounded(px(radii::BUTTON))
                                    .cursor_pointer()
                                    .text_color(palette.accent.to_hsla())
                                    .hover(|s| s.bg(palette.hover.to_hsla()))
                                    .on_click(|_, _, cx| {
                                        common::update_store(cx, false, |s, _| {
                                            if s.filters.domain.as_ref().is_some_and(|d| {
                                                s.prefs.hidden_domains.iter().any(|h| h == &d.host)
                                            }) {
                                                s.filters.domain = None;
                                            }
                                            s.prefs.hidden_domains.clear();
                                            s.save_prefs();
                                        })
                                    })
                                    .child(SharedString::from("Restore all")),
                                palette,
                            )),
                    )
                    .children(hidden.into_iter().map(|host| {
                        let restore = host.clone();
                        let row_key = RowKey::HiddenDomain(host.clone());
                        let show_actions =
                            self.is_row_actions_visible(&row_key, false, false, window);
                        let kb_focused = self.is_row_kb_focused(&row_key, window);
                        nav.push(NavEntry {
                            key: row_key.clone(),
                            action: NavAction::RestoreDomain(host.clone()),
                            expand_id: None,
                            menu: None,
                        });
                        let hover_key = row_key.clone();
                        div()
                            .id(SharedString::from(format!("hidden-domain-{host}")))
                            .role(Role::TreeItem)
                            .aria_label(format!("Hidden domain {host}"))
                            .flex()
                            .items_center()
                            .px(px(space::XS))
                            .min_h(px(metrics::ROW_HEIGHT_DENSE))
                            .rounded(px(radii::DOMAIN_NODE))
                            .hover(|s| s.bg(palette.hover.to_hsla()))
                            .when(kb_focused, |el| el.shadow(focus_ring_inset_shadow(palette)))
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                this.set_hovered_row(hover_key.clone(), *hovered, cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(host.clone())),
                            )
                            .when(show_actions, |el| {
                                el.child(Self::row_action(
                                    SharedString::from(format!("restore-{host}")),
                                    IconName::Eye,
                                    format!("Restore {host}"),
                                    false,
                                    false,
                                    palette,
                                    move |_, _, cx| {
                                        common::update_store(cx, false, |s, _| {
                                            s.set_domain_hidden(&restore, false)
                                        })
                                    },
                                ))
                            })
                    }))
                    .into_any_element(),
            );
        }
        out.push(Self::reveal("sidebar-domains-body", rows));
        out
    }

    fn render_footer(
        &self,
        palette: &StreamglassPalette,
        glass_active: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (query_empty, tls_count) = {
            let s = self.store.read(cx);
            (
                s.filters.sidebar_query.is_empty(),
                s.snapshot.settings.settings.tls_domains.len(),
            )
        };
        let filter_focused = self.filter.read(cx).focus_handle(cx).is_focused(window);
        let tls_tooltip = format!(
            "{tls_count} domain{} on TLS allowlist · Open HTTPS / TLS settings",
            if tls_count == 1 { "" } else { "s" }
        );
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .p(px(space::MD))
            .border_t_1()
            .border_color(palette.line_subtle.to_hsla())
            // On the glass hover panel the footer stays clear so the material runs to the bottom.
            .when(!glass_active, |d| d.bg(palette.sidebar.to_hsla()))
            .child(
                div()
                    .id("sidebar-filter")
                    .key_context(contexts::SIDEBAR_FILTER)
                    .on_action(cx.listener(|this, _: &ClearSidebarFilter, window, cx| {
                        this.clear_filter(window, cx)
                    }))
                    .h(px(metrics::CONTROL_MD))
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .px(px(space::MD))
                    .rounded_full()
                    .border_1()
                    .border_color(
                        if filter_focused {
                            palette.accent
                        } else {
                            palette.control_border
                        }
                        .to_hsla(),
                    )
                    .when(filter_focused, |el| el.shadow(focus_ring_shadow(palette)))
                    .bg(if glass_active {
                        palette.input.opacity(0.55)
                    } else {
                        palette.input
                    }
                    .to_hsla())
                    .child(icon(IconName::ListFilter, metrics::ICON_SM, palette.muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.filter).appearance(false).small()),
                    )
                    .when(!query_empty, |el| {
                        el.child(Self::row_action(
                            "clear-sidebar-filter",
                            IconName::X,
                            "Clear sidebar filter",
                            false,
                            false,
                            palette,
                            cx.listener(|this, _, window, cx| this.clear_filter(window, cx)),
                        ))
                    }),
            )
            .child(focusable_button(
                div()
                    .id("tls-allowlist-link")
                    .aria_label(tls_tooltip.clone())
                    .h(px(metrics::CONTROL_MD))
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .px(px(space::MD))
                    .rounded(px(radii::SELECTED_ROW))
                    .cursor_pointer()
                    .text_size(px(typography::TOOLBAR_LABEL))
                    .text_color(palette.text_secondary.to_hsla())
                    .hover(|s| s.bg(palette.hover.to_hsla()))
                    .tooltip_text(tls_tooltip)
                    .on_click(|_, _, cx| {
                        common::route(
                            UtilityWindowRoute::Settings {
                                section: Some(SettingsSection::Tls),
                            },
                            cx,
                        )
                    })
                    .child(icon(
                        IconName::ShieldCheck,
                        metrics::ICON_MD,
                        palette.text_secondary,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from("TLS allowlist")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(space::XXS))
                            .text_size(px(typography::BADGE))
                            .text_color(palette.muted.to_hsla())
                            .child(SharedString::from(tls_count.to_string()))
                            .child(icon(
                                IconName::ChevronRight,
                                metrics::ICON_SM,
                                palette.muted,
                            )),
                    ),
                palette,
            ))
    }

    fn render_panel(
        &mut self,
        width: f32,
        palette: &StreamglassPalette,
        glass_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pinned = self.store.read(cx).prefs.sidebar_pinned;
        let mut nav = Vec::new();
        let mut body: Vec<AnyElement> = Vec::new();
        body.extend(self.render_library(palette, window, &mut nav, cx));
        body.extend(self.render_favorites(palette, window, &mut nav, cx));
        body.push(
            div()
                .relative()
                .flex()
                .flex_col()
                .children(self.render_applications(palette, window, &mut nav, cx))
                .child(walkthrough_target(targets::SIDEBAR_APPLICATIONS))
                .into_any_element(),
        );
        body.push(
            div()
                .relative()
                .flex()
                .flex_col()
                .children(self.render_devices(palette, window, &mut nav, cx))
                .child(walkthrough_target(targets::SIDEBAR_DEVICES))
                .into_any_element(),
        );
        body.push(
            div()
                .relative()
                .flex()
                .flex_col()
                .children(self.render_domains(palette, window, &mut nav, cx))
                .child(walkthrough_target(targets::SIDEBAR_DOMAINS))
                .into_any_element(),
        );
        self.nav_entries = nav;
        let pin_tooltip = if pinned {
            "Let the sidebar collapse (⌥⌘S)"
        } else {
            "Keep the sidebar expanded (⌥⌘S)"
        };
        div()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .when(!glass_active, |d| d.bg(palette.sidebar.to_hsla()))
            .text_size(px(typography::BASE))
            .child(focusable_button_inset(
                div()
                    .id("sidebar-pin")
                    .aria_label(pin_tooltip)
                    .flex_none()
                    .h(px(metrics::CONTROL_MD))
                    .mx(px(space::XL))
                    .mt(px(space::LG))
                    .flex()
                    .items_center()
                    .justify_end()
                    .cursor_pointer()
                    .tooltip_text(pin_tooltip)
                    .on_click(|_, _, cx| {
                        common::update_store(cx, false, |s, _| s.toggle_sidebar_pinned())
                    })
                    .child(
                        div()
                            .size(px(metrics::CONTROL_SM))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(radii::BUTTON))
                            .when_else(
                                pinned,
                                |el| el.bg(palette.selection.to_hsla()),
                                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
                            )
                            .child(icon(
                                IconName::PanelLeft,
                                metrics::ICON_MD,
                                if pinned {
                                    palette.selection_icon
                                } else {
                                    palette.text_secondary
                                },
                            )),
                    ),
                palette,
            ))
            .child(
                div()
                    .id("sidebar-scroll")
                    .role(Role::Tree)
                    .aria_label("Sidebar navigation")
                    .track_focus(&self.list_focus)
                    .on_key_down(cx.listener(Self::on_list_key_down))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(space::MD))
                    .pb(px(space::MD))
                    .children(body),
            )
            .child(self.render_footer(palette, glass_active, window, cx))
    }

    /// One 32px rail icon (`nav-row` collapsed): selected rows keep the live highlight.
    fn rail_item(
        id: impl Into<gpui_kit::ElementId>,
        selected: bool,
        kb_focused: bool,
        tooltip: impl Into<SharedString>,
        palette: &StreamglassPalette,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let tooltip: SharedString = tooltip.into();
        div()
            .id(id)
            .role(Role::Button)
            .aria_label(tooltip.clone())
            .aria_selected(selected)
            .relative()
            .size(px(metrics::CONTROL_LG))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(radii::SELECTED_ROW))
            .cursor_pointer()
            .when_else(
                selected,
                |el| el.bg(palette.selection.to_hsla()),
                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
            )
            .when(kb_focused, |el| el.shadow(focus_ring_inset_shadow(palette)))
            .tooltip_text(tooltip)
    }

    /// The collapsed 48px rail, built from the same live data as the panel: panel toggle, library
    /// entries, paused count badge, applications, devices, domain globe, filter and TLS link.
    fn render_rail(
        &mut self,
        palette: &StreamglassPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (
            library,
            apps,
            devices,
            device_names,
            labels,
            selected_app,
            selected_device,
            domain_active,
            paused,
            tls_count,
        ) = {
            let s = self.store.read(cx);
            let f = &s.filters;
            let devices = s.devices_rc();
            let names: Vec<String> = devices
                .iter()
                .map(|d| s.device_display_name(&d.id))
                .collect();
            let paused = s
                .snapshot
                .pending
                .first()
                .map(|g| (s.snapshot.pending.len(), g.record_id.clone()));
            (
                (f.library, f.application.is_none() && f.device.is_none()),
                s.applications_rc(),
                devices,
                names,
                s.prefs.device_labels.clone(),
                f.application.clone(),
                f.device.clone(),
                f.domain.is_some(),
                paused,
                s.snapshot.settings.settings.tls_domains.len(),
            )
        };
        let mut rail_entries: Vec<RailEntry> = Vec::new();
        let mut items: Vec<AnyElement> = Vec::new();
        let toggle_key = RailKey::Toggle;
        rail_entries.push(RailEntry {
            key: toggle_key.clone(),
            action: RailAction::TogglePin,
        });
        items.push(
            Self::rail_item(
                "rail-toggle",
                false,
                self.is_rail_kb_focused(&toggle_key, window),
                "Keep the sidebar expanded (⌥⌘S)",
                palette,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.focused_rail = Some(toggle_key.clone());
                common::update_store(cx, false, |s, _| s.toggle_sidebar_pinned());
            }))
            .child(icon(
                IconName::PanelLeft,
                metrics::ICON_MD,
                palette.text_secondary,
            ))
            .into_any_element(),
        );
        let rule = || {
            div()
                .flex_none()
                .w(px(20.))
                .h(px(1.))
                .my(px(2.))
                .bg(palette.line_subtle.to_hsla())
                .into_any_element()
        };
        items.push(rule());
        let drop_accent = palette.accent.to_hsla();
        let drop_bg = palette.selection.to_hsla();
        for (entry, glyph) in [
            (Library::All, IconName::Globe),
            (Library::Sse, IconName::Radio),
            (Library::Pinned, IconName::Pin),
            (Library::Saved, IconName::Bookmark),
        ] {
            let selected = library.0 == entry && (entry != Library::All || library.1);
            let can_drop = matches!(entry, Library::Pinned | Library::Saved);
            let rkey = RailKey::Library(entry as usize);
            rail_entries.push(RailEntry {
                key: rkey.clone(),
                action: RailAction::Library(entry),
            });
            items.push(
                Self::rail_item(
                    ("rail-library", entry as usize),
                    selected,
                    self.is_rail_kb_focused(&rkey, window),
                    entry.label(),
                    palette,
                )
                .when(can_drop, |el| {
                    el.drag_over::<common::DraggedCaptures>(move |style, _, _, _| {
                        style.bg(drop_bg).border_1().border_color(drop_accent)
                    })
                    .on_drop(move |drag: &common::DraggedCaptures, _, cx| match entry {
                        Library::Pinned => common::set_pinned(drag.ids.clone(), true, cx),
                        Library::Saved => common::set_saved(drag.ids.clone(), true, cx),
                        _ => {}
                    })
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_rail = Some(rkey.clone());
                    common::update_store(cx, true, |s, _| select_library(s, entry));
                }))
                .child(icon(
                    glyph,
                    metrics::ICON_LG,
                    if selected {
                        palette.selection_icon
                    } else {
                        palette.text_secondary
                    },
                ))
                .into_any_element(),
            );
        }
        if let Some((count, record_id)) = paused {
            let rkey = RailKey::Paused;
            rail_entries.push(RailEntry {
                key: rkey.clone(),
                action: RailAction::Paused(record_id.clone()),
            });
            let badge = paused_badge_text(count);
            items.push(
                Self::rail_item(
                    "rail-paused",
                    false,
                    self.is_rail_kb_focused(&rkey, window),
                    format!(
                        "{count} paused request{} · click to review",
                        if count == 1 { "" } else { "s" }
                    ),
                    palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_rail = Some(rkey.clone());
                    let id = record_id.clone();
                    common::update_store(cx, true, |s, _| {
                        s.update_table_selection(crate::state::SelectionInput::Only(id));
                    });
                }))
                .child(icon(IconName::Pause, metrics::ICON_LG, palette.q_warn))
                .child(
                    div()
                        .absolute()
                        .top(px(1.))
                        .right(px(1.))
                        .min_w(px(14.))
                        .h(px(14.))
                        .px(px(3.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(palette.q_warn.to_hsla())
                        .text_color(palette.q_on_accent.to_hsla())
                        .text_size(px(9.))
                        .font_weight(FontWeight::BOLD)
                        .child(SharedString::from(badge)),
                )
                .into_any_element(),
            );
        }
        if !apps.is_empty() {
            items.push(rule());
        }
        for app in apps.iter() {
            let selected = selected_app.as_deref() == Some(app.id.as_str());
            let rkey = RailKey::App(app.id.clone());
            rail_entries.push(RailEntry {
                key: rkey.clone(),
                action: RailAction::App(app.id.clone()),
            });
            let id = app.id.clone();
            items.push(
                Self::rail_item(
                    SharedString::from(format!("rail-app-{}", app.id)),
                    selected,
                    self.is_rail_kb_focused(&rkey, window),
                    app.name.clone(),
                    palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_rail = Some(rkey.clone());
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_application(s, id));
                }))
                .child(app_icon(
                    &mut self.app_icon_cache,
                    &app.name,
                    &app.id,
                    app.icon.as_deref(),
                ))
                .into_any_element(),
            );
        }
        if !devices.is_empty() {
            items.push(rule());
        }
        for (device, name) in devices.iter().zip(device_names) {
            let label = labels.get(&device.id);
            let selected = selected_device.as_deref() == Some(device.id.as_str());
            let tint = label
                .map(|l| resolve_device_tint(&l.color, palette))
                .unwrap_or(if selected {
                    palette.selection_icon
                } else {
                    palette.text_secondary
                });
            let rkey = RailKey::Device(device.id.clone());
            rail_entries.push(RailEntry {
                key: rkey.clone(),
                action: RailAction::Device(device.id.clone()),
            });
            let id = device.id.clone();
            let effective_platform = if (device.platform.is_empty() || device.platform == "generic")
                && crate::state::is_loopback_device_id(&device.id)
            {
                "mac"
            } else {
                device.platform.as_str()
            };
            items.push(
                Self::rail_item(
                    SharedString::from(format!("rail-device-{}", device.id)),
                    selected,
                    self.is_rail_kb_focused(&rkey, window),
                    name,
                    palette,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.focused_rail = Some(rkey.clone());
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_device(s, Some(id)));
                }))
                .child(icon(
                    device_icon(label.map(|l| l.icon), effective_platform),
                    metrics::ICON_LG,
                    tint,
                ))
                .into_any_element(),
            );
        }
        items.push(rule());
        let domains_key = RailKey::Domains;
        rail_entries.push(RailEntry {
            key: domains_key.clone(),
            action: RailAction::OpenDomains,
        });
        items.push(
            Self::rail_item(
                "rail-domains",
                domain_active,
                self.is_rail_kb_focused(&domains_key, window),
                "Domains · opens the sidebar",
                palette,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.focused_rail = Some(domains_key.clone());
                common::update_store(cx, false, |s, _| {
                    if !s.prefs.sidebar_pinned {
                        s.toggle_sidebar_pinned();
                    }
                });
            }))
            .child(icon(
                IconName::Globe,
                metrics::ICON_LG,
                if domain_active {
                    palette.selection_icon
                } else {
                    palette.text_secondary
                },
            ))
            .into_any_element(),
        );
        let filter_key = RailKey::Filter;
        let tls_key = RailKey::Tls;
        rail_entries.push(RailEntry {
            key: filter_key.clone(),
            action: RailAction::FocusFilter,
        });
        rail_entries.push(RailEntry {
            key: tls_key.clone(),
            action: RailAction::OpenTls,
        });
        self.rail_entries = rail_entries;

        div()
            .id("sidebar-rail")
            .w(px(metrics::SIDEBAR_RAIL_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .bg(palette.sidebar.to_hsla())
            .track_focus(&self.rail_focus)
            .on_key_down(cx.listener(Self::on_rail_key_down))
            .child(
                div()
                    .id("sidebar-rail-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(space::XS))
                    .pt(px(space::LG))
                    .pb(px(space::MD))
                    .px(px(space::SM))
                    .overflow_y_scroll()
                    .children(items),
            )
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(space::XS))
                    .py(px(space::MD))
                    .border_t_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .child(
                        Self::rail_item(
                            "rail-filter",
                            false,
                            self.is_rail_kb_focused(&filter_key, window),
                            "Filter sidebar (⇧⌘F)",
                            palette,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.focused_rail = Some(filter_key.clone());
                            this.run_rail_action(RailAction::FocusFilter, window, cx);
                        }))
                        .child(icon(
                            IconName::ListFilter,
                            metrics::ICON_MD,
                            palette.text_secondary,
                        )),
                    )
                    .child(
                        Self::rail_item(
                            "rail-tls",
                            false,
                            self.is_rail_kb_focused(&tls_key, window),
                            format!(
                                "TLS allowlist ({tls_count} domain{})",
                                if tls_count == 1 { "" } else { "s" }
                            ),
                            palette,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.focused_rail = Some(tls_key.clone());
                            this.run_rail_action(RailAction::OpenTls, window, cx);
                        }))
                        .child(icon(
                            IconName::ShieldCheck,
                            metrics::ICON_MD,
                            palette.text_secondary,
                        )),
                    ),
            )
    }

    fn render_hover_flyout(
        panel: AnyElement,
        target_width: f32,
        animated_width: f32,
        progress: f32,
        glass_active: bool,
        palette: &StreamglassPalette,
    ) -> AnyElement {
        let opacity = 0.6 + 0.4 * progress;
        if glass_active {
            div()
                .absolute()
                .top_0()
                .left_0()
                .h_full()
                .w(px(animated_width))
                .opacity(opacity)
                .overflow_hidden()
                .border_r_1()
                .border_color(palette.glass_hairline().to_hsla())
                .child(glass_capsule(
                    "sb-hover",
                    GlassSpec {
                        style: GlassStyle::Sidebar,
                        radius: GlassRadius::Fixed(10.0),
                        tint: Some(palette.sidebar.opacity(0.58)),
                        layer: GlassLayer::Chrome,
                        scope: "sb",
                        fallback_bg: palette.sidebar,
                        fallback_border: None,
                    },
                    // The glass starts `HOVER_GLASS_BLEED` left of the window edge and the wrapper
                    // clips it, so only the right-hand corners are rounded.
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(px(-HOVER_GLASS_BLEED))
                        .right_0()
                        .pl(px(HOVER_GLASS_BLEED))
                        .overflow_hidden()
                        .occlude()
                        .child(div().h_full().w(px(target_width)).child(panel)),
                ))
                .into_any_element()
        } else {
            let shadow = common::menu_shadow(palette.menu_shadow);
            deferred(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .h_full()
                    .w(px(animated_width))
                    .opacity(opacity)
                    .overflow_hidden()
                    .border_r_1()
                    .border_color(palette.line.to_hsla())
                    .shadow(shadow)
                    .occlude()
                    .child(div().h_full().w(px(target_width)).child(panel)),
            )
            .into_any_element()
        }
    }
}

fn text_button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    palette: &StreamglassPalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    focusable_button(
        div()
            .id(id)
            .aria_label(label)
            .h(px(metrics::CONTROL_MD))
            .px(px(11.))
            .flex()
            .items_center()
            .justify_center()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .rounded(px(radii::BUTTON))
            .cursor_pointer()
            .text_size(px(typography::TOOLBAR_LABEL))
            .font_weight(FontWeight::MEDIUM)
            .when_else(
                primary,
                |el| {
                    el.bg(palette.accent.to_hsla())
                        .text_color(palette.q_on_accent.to_hsla())
                },
                |el| {
                    el.border_1()
                        .border_color(palette.control_border.to_hsla())
                        .text_color(palette.text_secondary.to_hsla())
                        .hover(|s| s.bg(palette.hover.to_hsla()))
                },
            )
            .child(SharedString::from(label)),
        palette,
    )
}

/// Application icon: the engine's PNG data URL when present (cached per app ID), else the colored initials badge.
fn app_icon(
    cache: &mut HashMap<String, (String, Arc<gpui_kit::Image>)>,
    name: &str,
    id: &str,
    icon_data: Option<&str>,
) -> AnyElement {
    if let Some(data) = icon_data.and_then(|d| d.strip_prefix("data:image/png;base64,")) {
        let image = if let Some((cached_src, cached_img)) = cache.get(id)
            && cached_src == data
        {
            Some(Arc::clone(cached_img))
        } else if let Some(bytes) = decode_base64(data) {
            let img = Arc::new(gpui_kit::Image::from_bytes(
                gpui_kit::ImageFormat::Png,
                bytes,
            ));
            if !id.is_empty() {
                cache.insert(id.to_string(), (data.to_string(), Arc::clone(&img)));
            }
            Some(img)
        } else {
            None
        };
        if let Some(image) = image {
            return gpui_kit::img(image)
                .size(px(metrics::ICON_LG))
                .rounded(px(radii::BADGE))
                .flex_none()
                .into_any_element();
        }
    }
    div()
        .size(px(metrics::ICON_LG))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(px(radii::BADGE))
        .bg(app_badge_color(name, id))
        .text_color(gpui_kit::white())
        .text_size(px(9.))
        .font_weight(FontWeight::BOLD)
        .child(SharedString::from(app_badge_initials(name)))
        .into_any_element()
}

/// Minimal standard base64 decoder for engine-supplied PNG icons (no extra dependency).
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let trimmed: &[u8] = {
        let mut end = bytes.len();
        while end > 0 && bytes[end - 1] == b'=' {
            end -= 1;
        }
        &bytes[..end]
    };
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    for chunk in trimmed.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= value(c)? << (18 - 6 * i);
        }
        let n = chunk.len();
        if n < 2 {
            return None;
        }
        out.push((acc >> 16) as u8);
        if n > 2 {
            out.push((acc >> 8) as u8);
        }
        if n > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

/// How far the hover panel's glass extends past the window's left edge (hides its left corners).
const HOVER_GLASS_BLEED: f32 = 16.0;

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let (pinned, width) = {
            let s = self.store.read(cx);
            (s.prefs.sidebar_pinned, s.prefs.sidebar_width)
        };
        let held = walkthrough_holds_sidebar(cx);
        let is_expanded = pinned || held;
        let flyout_target_w = hover_panel_width(width);

        let pin_policy = if is_expanded {
            Transition::new(Duration::from_millis(motion::SIDEBAR_MS)).ease(ease_out_quint())
        } else {
            Transition::new(Duration::from_millis(motion::SIDEBAR_OUT_MS)).ease(ease_out_cubic)
        };
        let pin_sample = transition_with_status(
            "sidebar-pin-progress",
            if is_expanded { 1.0_f32 } else { 0.0_f32 },
            pin_policy,
            window,
            cx,
        );
        let pin_animating = matches!(
            pin_sample.status,
            MotionStatus::Delayed | MotionStatus::Running
        );

        let flyout_open = !is_expanded && self.rail_hovered;
        let flyout_policy = if flyout_open {
            Transition::new(Duration::from_millis(motion::SIDEBAR_MS)).ease(ease_out_quint())
        } else {
            Transition::new(Duration::from_millis(motion::SIDEBAR_OUT_MS)).ease(ease_out_cubic)
        };
        let flyout_sample = transition_with_status(
            "sidebar-hover-expand",
            if flyout_open { 1.0_f32 } else { 0.0_f32 },
            flyout_policy,
            window,
            cx,
        );
        let flyout_progress = flyout_sample.value.clamp(0.0, 1.0);
        let show_flyout = !is_expanded
            && (flyout_open
                || flyout_progress > 0.001
                || matches!(
                    flyout_sample.status,
                    MotionStatus::Delayed | MotionStatus::Running
                ));

        let active_menu = self.domain_menu.as_ref().or(self.device_menu.as_ref());
        let menu = active_menu.map(|(menu, position, _)| {
            deferred(
                anchored()
                    .position(*position)
                    .snap_to_window_with_margin(px(metrics::CONTEXT_MENU_VIEWPORT_MARGIN))
                    .child(menu.clone()),
            )
            .with_priority(2)
        });
        let editor_width = if is_expanded { width } else { flyout_target_w };
        let editor_overlay = self
            .editor
            .as_ref()
            .map(|editor| self.render_device_editor(editor, editor_width, &palette, cx));

        // AppKit renders glass in a non-key window with a lighter inactive look, which turned the
        // whole sidebar gray whenever another window had focus. So the hover panel uses glass
        // only while this window is key, and the flat fill otherwise.
        if self.activation.is_none() {
            self.activation = Some(cx.observe_window_activation(window, |_, _, cx| cx.notify()));
        }
        let glass_active = glass::is_active(cx) && window.is_window_active();
        let root = div()
            .id("sidebar")
            .relative()
            .h_full()
            .flex_none()
            .text_color(palette.text.to_hsla())
            .on_mouse_exit(cx.listener(|this, _, _, cx| {
                if this.hovered_row.take().is_some() {
                    cx.notify();
                }
            }))
            .children(menu)
            .children(editor_overlay)
            .child(glass_scope_begin("sb"));

        if is_expanded || (pin_animating && !show_flyout) {
            let current_w = if is_expanded && !pin_animating {
                width
            } else {
                metrics::SIDEBAR_RAIL_WIDTH
                    + (width - metrics::SIDEBAR_RAIL_WIDTH) * pin_sample.value.clamp(0.0, 1.0)
            };
            // The pinned sidebar stays a flat panel; only the floating hover panel uses glass.
            let panel = self.render_panel(width, &palette, false, window, cx);
            root.w(px(current_w))
                .overflow_hidden()
                .child(panel)
                .child(glass_scope_sweep("sb"))
        } else if show_flyout {
            let panel = self
                .render_panel(flyout_target_w, &palette, glass_active, window, cx)
                .into_any_element();
            let rail = self.render_rail(&palette, window, cx).into_any_element();
            let animated_w = metrics::SIDEBAR_RAIL_WIDTH
                + (flyout_target_w - metrics::SIDEBAR_RAIL_WIDTH) * flyout_progress;
            root.w(px(metrics::SIDEBAR_RAIL_WIDTH))
                .child(rail)
                .child(Self::render_hover_flyout(
                    panel,
                    flyout_target_w,
                    animated_w,
                    flyout_progress,
                    glass_active,
                    &palette,
                ))
                .child(glass_scope_sweep("sb"))
        } else {
            unregister_walkthrough_targets(
                &[
                    targets::SIDEBAR_DEVICES,
                    targets::SIDEBAR_APPLICATIONS,
                    targets::SIDEBAR_DOMAINS,
                ],
                cx,
            );
            let rail = self.render_rail(&palette, window, cx).into_any_element();
            root.w(px(metrics::SIDEBAR_RAIL_WIDTH))
                .child(rail)
                .child(glass_scope_sweep("sb"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(host: &str, path: Option<&str>, children: Vec<DomainNode>, more: usize) -> DomainNode {
        DomainNode {
            host: host.into(),
            path: path.map(str::to_string),
            label: path
                .map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
                .unwrap_or_else(|| host.into()),
            count: 1,
            encrypted: path.is_none().then_some(0),
            children,
            more,
        }
    }

    #[test]
    fn app_badge_matches_renderer() {
        assert_eq!(app_badge_initials("  safari "), "SA");
        assert_eq!(app_badge_initials("--"), "?");
        assert_eq!(app_badge_initials("9to5 Mac"), "9T");
        // FNV-1a of "a": 0xe40c292c → 3826002220 % 360.
        assert_eq!(app_badge_hue("a"), 3_826_002_220 % 360);
        assert_eq!(app_badge_hue(""), 2_166_136_261 % 360);
    }

    #[test]
    fn device_icons_follow_label_then_platform() {
        assert_eq!(device_icon(None, "ios"), IconName::Smartphone);
        assert_eq!(
            device_icon(Some(DeviceIcon::Auto), "android"),
            IconName::Bot
        );
        assert_eq!(
            device_icon(Some(DeviceIcon::Mac), "android"),
            IconName::Laptop
        );
        assert_eq!(device_icon(None, "generic"), IconName::Globe);
    }

    #[test]
    fn all_device_swatches_pass_validation_and_resolve_for_both_themes() {
        assert_eq!(DEVICE_SWATCHES[0].0, DEFAULT_DEVICE_COLOR);
        for (dark_hex, light_hex, _) in DEVICE_SWATCHES {
            assert!(
                device_label_from_editor("Device", dark_hex, DeviceIcon::Auto).is_some(),
                "swatch {dark_hex} must pass validation"
            );
            assert!(Color::parse(dark_hex).is_some());
            assert!(Color::parse(light_hex).is_some());
        }
        assert_eq!(
            resolve_device_tint("#7db3ff", &StreamglassPalette::dark()),
            Color::parse("#7db3ff").unwrap()
        );
        assert_eq!(
            resolve_device_tint("#7db3ff", &StreamglassPalette::light()),
            Color::parse("#2f6fc4").unwrap()
        );
    }

    #[test]
    fn domain_rows_expand_and_show_more_footnote() {
        let tree = vec![node(
            "api.example.test",
            None,
            vec![node(
                "api.example.test",
                Some("/v1"),
                vec![node("api.example.test", Some("/v1/users"), vec![], 0)],
                0,
            )],
            3,
        )];
        let mut expanded = HashSet::new();
        assert_eq!(visible_domain_rows(&tree, &expanded).len(), 1);
        expanded.insert("api.example.test".to_string());
        let rows = visible_domain_rows(&tree, &expanded);
        assert_eq!(rows.len(), 3, "host, /v1, +3 more");
        assert_eq!(rows[2], (1, None, 3));
        expanded.insert("api.example.test/v1".to_string());
        assert_eq!(visible_domain_rows(&tree, &expanded).len(), 4);
        let active = DomainFilter {
            host: "api.example.test".into(),
            path: Some("/v1".into()),
        };
        assert!(domain_row_active(Some(&active), &tree[0].children[0]));
        assert!(!domain_row_active(Some(&active), &tree[0]));
    }

    #[test]
    fn domain_notes() {
        assert_eq!(
            domain_tree_note(true, true, 0),
            Some("Hosts appear when they send traffic.")
        );
        assert_eq!(
            domain_tree_note(true, true, 2),
            Some("All domains are hidden.")
        );
        assert_eq!(
            domain_tree_note(false, true, 0),
            Some("No matching domains.")
        );
        assert_eq!(domain_tree_note(false, false, 0), None);
    }

    #[test]
    fn device_label_editor_validates() {
        let label = device_label_from_editor("  Pixel 9 ", "#7DB3FF", DeviceIcon::Android).unwrap();
        assert_eq!(label.name, "Pixel 9");
        assert_eq!(label.color, "#7db3ff");
        assert!(device_label_from_editor("x", "blue", DeviceIcon::Auto).is_none());
        assert_eq!(
            device_label_from_editor(&"n".repeat(200), "#000000", DeviceIcon::Auto)
                .unwrap()
                .name
                .len(),
            80
        );
    }

    #[test]
    fn selection_helpers_reset_other_scopes() {
        let mut store = AppStore::default();
        store.filters.library = Library::Pinned;
        select_application(&mut store, "app".into());
        assert_eq!(
            (store.filters.library, store.filters.device.as_deref()),
            (Library::All, None)
        );
        select_device(&mut store, Some("10.0.0.2".into()));
        assert!(store.filters.application.is_none());
        select_library(&mut store, Library::Sse);
        assert!(store.filters.device.is_none());
    }

    #[test]
    fn step_index_wraps_in_both_directions() {
        assert_eq!(step_index(0, None, true), None);
        assert_eq!(step_index(3, None, true), Some(0));
        assert_eq!(step_index(3, None, false), Some(2));
        assert_eq!(step_index(3, Some(2), true), Some(0));
        assert_eq!(step_index(3, Some(0), false), Some(2));
    }

    #[test]
    fn hover_panel_width_clamps_saved_sidebar_width() {
        assert_eq!(hover_panel_width(180.0), metrics::SIDEBAR_HOVER_WIDTH);
        assert_eq!(hover_panel_width(280.0), 280.0);
        assert_eq!(hover_panel_width(420.0), SIDEBAR_HOVER_MAX_WIDTH);
    }

    #[test]
    fn paused_badge_caps_above_nine() {
        assert_eq!(paused_badge_text(1), "1");
        assert_eq!(paused_badge_text(9), "9");
        assert_eq!(paused_badge_text(12), "9+");
    }

    #[test]
    fn base64_decodes_png_payloads() {
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("aGk=").unwrap(), b"hi");
        assert!(decode_base64("@@@@").is_none());
    }
}
