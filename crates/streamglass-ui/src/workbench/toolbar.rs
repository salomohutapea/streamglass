//! Main-window toolbar (`F/Toolbar.tsx:39-82`, `F/toolbar.css`). It doubles as the macOS title
//! bar: 52px tall, hidden-inset traffic lights at (16, 20), 84px left inset (16px in full screen).
//!
//! Layout is the 3-column grid `minmax(max-content,1fr) minmax(0,auto) minmax(max-content,1fr)`:
//! - left: round capture button (Start/Pause/Resume, ⇧⌘P) + capsule {Export, Clear};
//! - center: status capsule (dot, brand, proxy address → Proxy settings, state → toggle capture,
//!   badges "No network", "N paused", "Filtered");
//! - right: capsules {Filter ⌘F, Commands ⌘K}, {Breakpoints, Scripts, Tools}, {Settings, Tour, Theme}.
//!
//! Icon buttons reveal their short label on hover; the accessible name stays the full label.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use crate::zoom::{self, fixed_px, px};
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, Anchor, Animation, AnyElement, App, Bounds, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseDownEvent, ParentElement as _, Pixels,
    Render, Role, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Toggled, Window, anchored, deferred, div, point, pulsating_between,
};

use super::common::{self, TooltipText as _, icon};
use crate::actions::{
    FocusSearch, OpenBreakpoints, OpenCommandPalette, OpenPausedBreakpoints, OpenScripts,
    OpenSettings, OpenTools, ShowWelcomeTour, ToggleTheme,
};
use crate::components::hover_button::{expand_icon_button_fixed, expand_icon_button_glass_fixed};
use crate::components::{
    GlassSpec, allow_window_drag, fade_in, focus_ring_inset_shadow, focusable_button,
    focusable_button_inset, glass, glass_capsule, glass_scope_begin, glass_scope_sweep,
    prevent_window_drag, window_header_frame,
};
use crate::overlays::walkthrough::{targets, walkthrough_target};
use crate::state::{AppStore, CaptureStatus, StoreEvent};
use crate::theme::{
    ActiveStreamglassTheme, Color, StreamglassPalette, ThemeMode, alpha, metrics, motion, radii,
    space, typography,
};

/// Which toolbar pieces are visible at a window width (`toolbar.css` breakpoints).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolbarLayout {
    pub show_address: bool,
    /// Between 981 and 1180px: show only `:port` so the port stays visible before overflowing.
    pub show_port_only: bool,
    pub show_brand: bool,
    pub compact: bool,
    pub show_tour_and_theme: bool,
    /// ≤760: the status capsule shows the state only.
    pub status_state_only: bool,
    pub show_first_capsule: bool,
}

/// Interactive toolbar items hidden by responsive breakpoints (`ToolbarLayout::hidden_items`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverflowItem {
    Export,
    Clear,
    Tour,
    Theme,
    ProxyAddress,
}

impl ToolbarLayout {
    pub fn for_width(width: f32) -> Self {
        let show_address = width > metrics::HIDE_PROXY_ADDRESS_AT;
        let show_brand = width > metrics::HIDE_BRAND_AT;
        Self {
            show_address,
            show_port_only: !show_address && show_brand,
            show_brand,
            compact: width <= metrics::COMPACT_TOOLBAR_AT,
            show_tour_and_theme: width > metrics::HIDE_TOUR_THEME_AT,
            status_state_only: width <= metrics::HIDE_TOUR_THEME_AT,
            show_first_capsule: width > metrics::HIDE_FIRST_CAPSULE_AT,
        }
    }

    /// Actionable toolbar items hidden at this width (`has_address` = proxy is listening).
    #[must_use]
    pub fn hidden_items(&self, has_address: bool) -> Vec<OverflowItem> {
        let mut items = Vec::new();
        if !self.show_first_capsule {
            items.push(OverflowItem::Export);
            items.push(OverflowItem::Clear);
        }
        if !self.show_tour_and_theme {
            items.push(OverflowItem::Tour);
            items.push(OverflowItem::Theme);
        }
        if has_address && ((!self.show_address && !self.show_port_only) || self.status_state_only) {
            items.push(OverflowItem::ProxyAddress);
        }
        items
    }

    /// Right padding of the toolbar. Panes whose header reaches the window's right edge (the
    /// docked inspector) use the same inset so their trailing buttons line up with the toolbar's.
    #[must_use]
    pub fn trailing_inset(&self) -> f32 {
        if self.compact { 10. } else { 14. }
    }
}

/// Extract `:port` from `host:port` (or `[ipv6]:port`) for the compact address view.
pub fn compact_proxy_port(address: &str) -> Option<String> {
    let (_, port) = address.rsplit_once(':')?;
    if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!(":{port}"))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    CopyAddress,
    CopyExports,
    OpenProxySettings,
    ExportAll,
    ClearAll,
    ShowTour,
    ToggleTheme,
}

fn address_menu_entries() -> Vec<(MenuAction, bool)> {
    vec![
        (MenuAction::CopyAddress, true),
        (MenuAction::CopyExports, true),
        (MenuAction::OpenProxySettings, true),
    ]
}

fn overflow_menu_entries(
    hidden: &[OverflowItem],
    has_address: bool,
    busy: bool,
    has_records: bool,
) -> Vec<(MenuAction, bool)> {
    let mut entries = Vec::new();
    if hidden
        .iter()
        .any(|i| matches!(i, OverflowItem::Export | OverflowItem::Clear))
    {
        let enabled = !busy && has_records;
        entries.push((MenuAction::ExportAll, enabled));
        entries.push((MenuAction::ClearAll, enabled));
    }
    if hidden
        .iter()
        .any(|i| matches!(i, OverflowItem::Tour | OverflowItem::Theme))
    {
        entries.push((MenuAction::ShowTour, true));
        entries.push((MenuAction::ToggleTheme, true));
    }
    if has_address && hidden.contains(&OverflowItem::ProxyAddress) {
        entries.push((MenuAction::CopyAddress, true));
        entries.push((MenuAction::CopyExports, true));
        entries.push((MenuAction::OpenProxySettings, true));
    }
    entries
}

/// Next enabled item index when pressing Up/Down in a toolbar menu.
fn next_enabled_index(enabled: &[bool], current: Option<usize>, down: bool) -> Option<usize> {
    let len = enabled.len();
    if len == 0 || !enabled.iter().any(|&ok| ok) {
        return None;
    }
    let start = match current {
        Some(idx) if idx < len => {
            if down {
                (idx + 1) % len
            } else {
                (idx + len - 1) % len
            }
        }
        _ => {
            if down {
                0
            } else {
                len - 1
            }
        }
    };
    for step in 0..len {
        let candidate = if down {
            (start + step) % len
        } else {
            (start + len - step) % len
        };
        if enabled[candidate] {
            return Some(candidate);
        }
    }
    None
}

/// `aria-label` of the status capsule.
pub fn status_aria_label(status: CaptureStatus, address: &str, offline: bool) -> String {
    let mut label = format!("Streamglass, {}", status.label());
    if !address.is_empty() {
        label.push_str(&format!(", listening on {address}"));
    }
    if offline {
        label.push_str(", no network");
    }
    label
}

/// `filterActive` (`App.tsx`): filter text or any extra condition row.
pub fn search_filter_active(store: &AppStore) -> bool {
    !store.filters.search.text.trim().is_empty() || !store.filters.search.conditions.is_empty()
}

/// Toolbar view.
pub struct Toolbar {
    store: Entity<AppStore>,
    /// Oscillation-proof expand-on-hover state (shared with every window's icon buttons).
    hover: common::HoverExpandTracker,
    address_menu_open: bool,
    overflow_open: bool,
    menu_selected: Option<usize>,
    address_menu_focus: FocusHandle,
    overflow_menu_focus: FocusHandle,
    restore_focus: Option<FocusHandle>,
    address_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    overflow_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    _subscription: Subscription,
}

impl Toolbar {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let subscription = cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
            if matches!(event, StoreEvent::Changed) {
                cx.notify();
            }
        });
        Self {
            store,
            hover: common::HoverExpandTracker::calm(),
            address_menu_open: false,
            overflow_open: false,
            menu_selected: None,
            address_menu_focus: cx.focus_handle(),
            overflow_menu_focus: cx.focus_handle(),
            restore_focus: None,
            address_bounds: Rc::new(Cell::new(None)),
            overflow_bounds: Rc::new(Cell::new(None)),
            _subscription: subscription,
        }
    }

    fn save_restore_focus(&mut self, window: &Window, cx: &App) {
        if self.restore_focus.is_none()
            && let Some(focused) = window.focused(cx)
            && !self.address_menu_focus.is_focused(window)
            && !self.overflow_menu_focus.is_focused(window)
        {
            self.restore_focus = Some(focused);
        }
    }

    fn close_menus(&mut self, window: Option<&mut Window>, restore: bool, cx: &mut Context<Self>) {
        self.address_menu_open = false;
        self.overflow_open = false;
        self.menu_selected = None;
        if let Some(window) = window {
            let menu_focused = self.address_menu_focus.is_focused(window)
                || self.overflow_menu_focus.is_focused(window);
            if restore && menu_focused {
                if let Some(prev) = self.restore_focus.take() {
                    prev.focus(window, cx);
                }
            } else {
                self.restore_focus = None;
            }
        } else {
            self.restore_focus = None;
        }
        cx.notify();
    }

    fn toggle_address_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.address_menu_open {
            self.close_menus(Some(window), true, cx);
            return;
        }
        self.save_restore_focus(window, cx);
        self.overflow_open = false;
        self.address_menu_open = true;
        self.menu_selected = None;
        self.address_menu_focus.focus(window, cx);
        cx.notify();
    }

    fn toggle_overflow_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.overflow_open {
            self.close_menus(Some(window), true, cx);
            return;
        }
        self.save_restore_focus(window, cx);
        self.address_menu_open = false;
        self.overflow_open = true;
        self.menu_selected = None;
        self.overflow_menu_focus.focus(window, cx);
        cx.notify();
    }

    fn run_menu_action(
        &mut self,
        action: MenuAction,
        address: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let restore = !matches!(
            action,
            MenuAction::OpenProxySettings | MenuAction::ClearAll | MenuAction::ShowTour
        );
        self.close_menus(Some(window), restore, cx);
        match action {
            MenuAction::CopyAddress => common::copy_proxy_address(address, cx),
            MenuAction::CopyExports => common::copy_proxy_shell_exports(address, cx),
            MenuAction::OpenProxySettings => common::open_proxy_settings(cx),
            MenuAction::ExportAll => common::export_all(cx),
            MenuAction::ClearAll => common::confirm_clear_captures(None, window, cx),
            MenuAction::ShowTour => window.dispatch_action(ShowWelcomeTour.boxed_clone(), cx),
            MenuAction::ToggleTheme => window.dispatch_action(ToggleTheme.boxed_clone(), cx),
        }
    }

    /// Forward a hover change with the pointer position so a layout shift under a stationary
    /// cursor (Scripts -> Breakpoints reflow) can never ping-pong, then prune finished collapses.
    fn set_hovered(
        &mut self,
        id: &'static str,
        hovered: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        crate::components::apply_hover(
            self,
            cx,
            |this: &mut Self| &mut this.hover,
            id,
            hovered,
            Some(window.mouse_position()),
        );
    }

    /// One `tool-button` (28px, min width 30, icon 16px, label revealed on hover).
    #[allow(clippy::too_many_arguments)]
    fn tool_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        text: &'static str,
        glyph: IconName,
        active: bool,
        disabled: bool,
        dot: Option<Color>,
        palette: &StreamglassPalette,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui_kit::Div> {
        let hovered = self.hover.is_hovered(id) && !disabled;
        let glass_active = glass::is_active(cx);
        // On glass, idle icons use the primary text colour: the secondary gray reads muddy once the
        // material sits behind it.
        let color = if disabled {
            palette.muted.opacity(alpha::DISABLED)
        } else if active {
            palette.accent
        } else if glass_active {
            palette.text
        } else {
            palette.text_secondary
        };
        let dark = ActiveStreamglassTheme::mode(cx).is_dark();
        let label_str: SharedString = label.into();
        // `expand_icon_button*_fixed` keeps toolbar controls unzoomed inside the 52px titlebar,
        // attaches any dot to the icon box, and handles immediate hover + pressed states.
        let button = if glass_active {
            expand_icon_button_glass_fixed(
                id, glyph, color, active, hovered, disabled, dark, dot, palette,
            )
        } else {
            expand_icon_button_fixed(id, glyph, color, active, hovered, disabled, dot, palette)
        };
        button
            .aria_label(label_str.clone())
            .tooltip_text(label_str)
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.set_hovered(id, *hovered && !disabled, window, cx);
            }))
            .when(!disabled, |el| {
                el.on_click(move |_, window, cx| on_click(window, cx))
            })
            .when(!disabled, |el| {
                el.children(self.hover.render_label_fixed(
                    id,
                    text,
                    space::SM,
                    typography::TOOLBAR_LABEL,
                    FontWeight::MEDIUM,
                ))
            })
    }

    fn capsule(
        slot_key: &'static str,
        palette: &StreamglassPalette,
        inner: gpui_kit::Div,
    ) -> gpui_kit::AnyElement {
        glass_capsule(
            slot_key,
            GlassSpec::chrome_pill("tb", palette.raised, Some(palette.line_strong)),
            inner
                .flex()
                .flex_none()
                .items_center()
                .gap(fixed_px(space::XXS))
                // 3px padding puts a 28px tool button centered inside a 34px capsule matching STATUS_CAPSULE_HEIGHT.
                .p(fixed_px(3.))
                .rounded_full(),
        )
    }

    fn popup_panel(
        &self,
        id: &'static str,
        width: f32,
        focus: &FocusHandle,
        trigger_bounds: Option<Bounds<Pixels>>,
        entries: Vec<(MenuAction, bool)>,
        address: String,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui_kit::Div> {
        let enabled_flags: Vec<bool> = entries.iter().map(|(_, ok)| *ok).collect();
        div()
            .id(id)
            .role(Role::Menu)
            .occlude()
            .track_focus(focus)
            .w(px(width))
            .p(px(space::XS))
            .flex()
            .flex_col()
            .rounded(px(radii::POPUP_MENU))
            .border_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.raised.to_hsla())
            .shadow(common::menu_shadow(palette.menu_shadow))
            .text_size(px(typography::CONTEXT_MENU))
            .text_color(palette.text.to_hsla())
            .on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                if !trigger_bounds.is_some_and(|b| b.contains(&event.position)) {
                    this.close_menus(None, false, cx);
                }
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "escape" => {
                        this.close_menus(Some(window), true, cx);
                        cx.stop_propagation();
                    }
                    "down" => {
                        this.menu_selected =
                            next_enabled_index(&enabled_flags, this.menu_selected, true);
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "up" => {
                        this.menu_selected =
                            next_enabled_index(&enabled_flags, this.menu_selected, false);
                        cx.notify();
                        cx.stop_propagation();
                    }
                    "enter" | "space" => {
                        if let Some(idx) = this.menu_selected
                            && let Some(&(action, true)) = entries.get(idx)
                        {
                            this.run_menu_action(action, &address, window, cx);
                            cx.stop_propagation();
                        }
                    }
                    _ => {}
                }
            }))
    }

    #[allow(clippy::too_many_arguments)]
    fn menu_item(
        id: &'static str,
        glyph: IconName,
        label: impl Into<SharedString>,
        trailing: Option<SharedString>,
        tooltip: Option<SharedString>,
        enabled: bool,
        selected: bool,
        mono: &SharedString,
        palette: &StreamglassPalette,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<gpui_kit::Div> {
        let fg = if enabled {
            palette.text
        } else {
            palette.muted.opacity(alpha::DISABLED)
        };
        let hover_bg = palette.hover.to_hsla();
        let active_bg = palette.selection.opacity(0.6).to_hsla();
        div()
            .id(id)
            .role(Role::MenuItem)
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::MD))
            .py(px(space::SM))
            .rounded(px(radii::COLUMN_MENU_ITEM))
            .text_color(fg.to_hsla())
            .when(selected && enabled, |el| {
                el.bg(hover_bg).shadow(focus_ring_inset_shadow(palette))
            })
            .when_some(tooltip, |el, tip| el.tooltip_text(tip))
            .when(enabled, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .active(move |s| s.bg(active_bg))
                    .on_click(move |_, window, cx| on_click(window, cx))
            })
            .child(icon(glyph, 13.0, fg))
            .child(div().flex_1().min_w_0().truncate().child(label.into()))
            .when_some(trailing, |el, detail| {
                el.child(
                    div()
                        .flex_none()
                        .font_family(mono.clone())
                        .text_size(px(typography::FOOTER_CHIP))
                        .text_color(palette.muted.to_hsla())
                        .child(detail),
                )
            })
    }

    fn menu_separator(palette: &StreamglassPalette) -> gpui_kit::Div {
        div()
            .my(px(space::XS))
            .h(px(1.))
            .bg(palette.line_subtle.to_hsla())
    }

    fn render_address_menu(
        &self,
        address: &str,
        mono: &SharedString,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.address_menu_open || address.is_empty() {
            return None;
        }
        let target = self.address_bounds.get()?;
        let copy_addr = address.to_string();
        let copy_exports = address.to_string();
        let entries = address_menu_entries();
        let panel = self
            .popup_panel(
                "tb-address-menu",
                260.0,
                &self.address_menu_focus,
                Some(target),
                entries,
                address.to_string(),
                palette,
                cx,
            )
            .child(Self::menu_item(
                "addr-copy",
                IconName::Copy,
                "Copy address",
                Some(SharedString::from(address.to_string())),
                None,
                true,
                self.menu_selected == Some(0),
                mono,
                palette,
                {
                    let entity = cx.entity().downgrade();
                    move |window, cx| {
                        let _ =
                            entity.update(cx, |this, cx| this.close_menus(Some(window), true, cx));
                        common::copy_proxy_address(&copy_addr, cx);
                    }
                },
            ))
            .child(Self::menu_item(
                "addr-copy-exports",
                IconName::Terminal,
                "Copy shell exports",
                None,
                Some(SharedString::from(common::proxy_shell_exports(address))),
                true,
                self.menu_selected == Some(1),
                mono,
                palette,
                {
                    let entity = cx.entity().downgrade();
                    move |window, cx| {
                        let _ =
                            entity.update(cx, |this, cx| this.close_menus(Some(window), true, cx));
                        common::copy_proxy_shell_exports(&copy_exports, cx);
                    }
                },
            ))
            .child(Self::menu_separator(palette))
            .child(Self::menu_item(
                "addr-settings",
                IconName::Settings,
                "Open Proxy settings",
                None,
                None,
                true,
                self.menu_selected == Some(2),
                mono,
                palette,
                {
                    let entity = cx.entity().downgrade();
                    move |window, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            this.close_menus(Some(window), false, cx);
                        });
                        common::open_proxy_settings(cx);
                    }
                },
            ));

        Some(
            deferred(
                anchored()
                    .anchor(Anchor::TopLeft)
                    .attach(target, Anchor::BottomLeft)
                    .offset(point(px(0.), px(space::SM)))
                    .snap_to_window_with_margin(px(space::MD))
                    .child(fade_in(panel, "tb-address-menu-in", motion::MENU_IN_MS)),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_overflow_menu(
        &self,
        hidden: &[OverflowItem],
        address: &str,
        dark: bool,
        busy: bool,
        has_records: bool,
        mono: &SharedString,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.overflow_open || hidden.is_empty() {
            return None;
        }
        let target = self.overflow_bounds.get()?;
        let has_records_group = hidden
            .iter()
            .any(|i| matches!(i, OverflowItem::Export | OverflowItem::Clear));
        let has_app_group = hidden
            .iter()
            .any(|i| matches!(i, OverflowItem::Tour | OverflowItem::Theme));
        let has_proxy_group = hidden.contains(&OverflowItem::ProxyAddress) && !address.is_empty();
        let entries = overflow_menu_entries(hidden, !address.is_empty(), busy, has_records);

        let mut panel = self.popup_panel(
            "tb-overflow-menu",
            232.0,
            &self.overflow_menu_focus,
            Some(target),
            entries,
            address.to_string(),
            palette,
            cx,
        );

        let mut idx = 0usize;
        let mut need_sep = false;
        if has_records_group {
            let records_enabled = !busy && has_records;
            panel = panel
                .child(Self::menu_item(
                    "overflow-export",
                    IconName::ArrowDownToLine,
                    "Export all captures",
                    None,
                    (!has_records)
                        .then_some(SharedString::from("Export all captures (no requests yet)")),
                    records_enabled,
                    self.menu_selected == Some(idx),
                    mono,
                    palette,
                    {
                        let entity = cx.entity().downgrade();
                        move |window, cx| {
                            let _ = entity
                                .update(cx, |this, cx| this.close_menus(Some(window), true, cx));
                            common::export_all(cx);
                        }
                    },
                ))
                .child(Self::menu_item(
                    "overflow-clear",
                    IconName::Trash,
                    "Delete all records",
                    None,
                    (!has_records)
                        .then_some(SharedString::from("Delete all records (no requests yet)")),
                    records_enabled,
                    self.menu_selected == Some(idx + 1),
                    mono,
                    palette,
                    {
                        let entity = cx.entity().downgrade();
                        move |window, cx| {
                            let _ = entity
                                .update(cx, |this, cx| this.close_menus(Some(window), false, cx));
                            common::confirm_clear_captures(None, window, cx);
                        }
                    },
                ));
            idx += 2;
            need_sep = true;
        }

        if has_app_group {
            if need_sep {
                panel = panel.child(Self::menu_separator(palette));
            }
            panel = panel
                .child(Self::menu_item(
                    "overflow-tour",
                    IconName::CircleQuestionMark,
                    "Welcome tour",
                    None,
                    None,
                    true,
                    self.menu_selected == Some(idx),
                    mono,
                    palette,
                    {
                        let entity = cx.entity().downgrade();
                        move |window, cx| {
                            let _ = entity
                                .update(cx, |this, cx| this.close_menus(Some(window), false, cx));
                            window.dispatch_action(ShowWelcomeTour.boxed_clone(), cx);
                        }
                    },
                ))
                .child(Self::menu_item(
                    "overflow-theme",
                    if dark { IconName::Sun } else { IconName::Moon },
                    if dark {
                        "Use light theme"
                    } else {
                        "Use dark theme"
                    },
                    None,
                    None,
                    true,
                    self.menu_selected == Some(idx + 1),
                    mono,
                    palette,
                    {
                        let entity = cx.entity().downgrade();
                        move |window, cx| {
                            let _ = entity
                                .update(cx, |this, cx| this.close_menus(Some(window), true, cx));
                            window.dispatch_action(ToggleTheme.boxed_clone(), cx);
                        }
                    },
                ));
            idx += 2;
            need_sep = true;
        }

        if has_proxy_group {
            if need_sep {
                panel = panel.child(Self::menu_separator(palette));
            }
            let copy_addr = address.to_string();
            let copy_exports = address.to_string();
            panel = panel
                .child(
                    div()
                        .px(px(space::MD))
                        .py(px(space::XS))
                        .font_family(mono.clone())
                        .text_size(px(typography::FOOTER_CHIP))
                        .text_color(palette.muted.to_hsla())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(SharedString::from(format!("Proxy · {address}"))),
                )
                .child(Self::menu_item(
                    "overflow-proxy-copy",
                    IconName::Copy,
                    "Copy address",
                    None,
                    None,
                    true,
                    self.menu_selected == Some(idx),
                    mono,
                    palette,
                    {
                        let entity = cx.entity().downgrade();
                        move |window, cx| {
                            let _ = entity
                                .update(cx, |this, cx| this.close_menus(Some(window), true, cx));
                            common::copy_proxy_address(&copy_addr, cx);
                        }
                    },
                ))
                .child(Self::menu_item(
                    "overflow-proxy-exports",
                    IconName::Terminal,
                    "Copy shell exports",
                    None,
                    Some(SharedString::from(common::proxy_shell_exports(address))),
                    true,
                    self.menu_selected == Some(idx + 1),
                    mono,
                    palette,
                    {
                        let entity = cx.entity().downgrade();
                        move |window, cx| {
                            let _ = entity
                                .update(cx, |this, cx| this.close_menus(Some(window), true, cx));
                            common::copy_proxy_shell_exports(&copy_exports, cx);
                        }
                    },
                ))
                .child(Self::menu_item(
                    "overflow-proxy-settings",
                    IconName::Settings,
                    "Open Proxy settings",
                    None,
                    None,
                    true,
                    self.menu_selected == Some(idx + 2),
                    mono,
                    palette,
                    {
                        let entity = cx.entity().downgrade();
                        move |window, cx| {
                            let _ = entity
                                .update(cx, |this, cx| this.close_menus(Some(window), false, cx));
                            common::open_proxy_settings(cx);
                        }
                    },
                ));
        }

        Some(
            deferred(
                anchored()
                    .anchor(Anchor::TopRight)
                    .attach(target, Anchor::BottomRight)
                    .offset(point(px(0.), px(space::SM)))
                    .snap_to_window_with_margin(px(space::MD))
                    .child(fade_in(panel, "tb-overflow-menu-in", motion::MENU_IN_MS)),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

fn dispatch(action: impl Action) -> impl Fn(&mut Window, &mut App) + 'static {
    move |window, cx| window.dispatch_action(action.boxed_clone(), cx)
}

impl Render for Toolbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let width = zoom::logical(window.viewport_size().width);
        let layout = ToolbarLayout::for_width(width);
        let fullscreen = window.is_fullscreen();

        let (
            status,
            address,
            offline,
            paused,
            filter_open,
            filter_active,
            busy,
            has_records,
            theme,
        ) = {
            let s = self.store.read(cx);
            (
                s.capture_status(),
                s.proxy_address(),
                s.connected && s.snapshot.lan_addresses.is_empty(),
                s.snapshot.pending.len(),
                s.filters.search.open,
                search_filter_active(s),
                s.busy,
                !s.snapshot.records.is_empty(),
                s.prefs.theme,
            )
        };
        let disconnected = status == CaptureStatus::Disconnected;
        let playing = status == CaptureStatus::Recording;

        let glass_active = glass::is_active(cx);
        let dark = theme == ThemeMode::Dark;
        let capsule_hover_bg = if glass_active {
            palette
                .text
                .opacity(if dark { 0.09 } else { 0.07 })
                .to_hsla()
        } else {
            palette.hover.to_hsla()
        };
        let capsule_active_bg = if glass_active {
            palette
                .text
                .opacity(if dark { 0.16 } else { 0.13 })
                .to_hsla()
        } else {
            palette.selection.opacity(0.6).to_hsla()
        };
        // --- left group -------------------------------------------------------------------
        let capture_disabled = busy || disconnected;
        let capture_hovered = self.hover.is_hovered("capture") && !capture_disabled;
        let capture_color = if capture_disabled {
            palette.muted.opacity(alpha::DISABLED)
        } else if playing {
            palette.text
        } else {
            palette.q_get
        };
        let capture_inner = prevent_window_drag(div().id("capture"))
            .relative()
            .h(fixed_px(metrics::CAPTURE_BUTTON_SIZE))
            .min_w(fixed_px(metrics::CAPTURE_BUTTON_SIZE))
            // Optical horizontal padding centering the 17px icon in the 36px circular capture CTA.
            .px(fixed_px(9.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .when(capture_hovered, |el| el.bg(capsule_hover_bg))
            .text_color(capture_color.to_hsla())
            .aria_label(status.capture_button_aria())
            .aria_toggled(if playing {
                Toggled::True
            } else {
                Toggled::False
            })
            .tooltip_text(format!("{} (⇧⌘P)", status.capture_button_aria()))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.set_hovered("capture", *hovered && !capture_disabled, window, cx);
            }))
            .when(!capture_disabled, |el| {
                focusable_button(
                    el.cursor_pointer()
                        .hover(move |s| s.bg(capsule_hover_bg))
                        .active(move |s| s.bg(capsule_active_bg))
                        .on_click(|_, _, cx| common::toggle_capture(cx)),
                    &palette,
                )
            })
            .when(capture_disabled, |el| el.role(Role::Button))
            .child(
                Icon::new(if playing {
                    IconName::Pause
                } else {
                    IconName::Play
                })
                .size(fixed_px(metrics::CAPTURE_ICON))
                .text_color(capture_color.to_hsla()),
            )
            .when(!capture_disabled, |el| {
                el.children(self.hover.render_label_fixed(
                    "capture",
                    status.capture_button_label(),
                    space::SM,
                    typography::TOOLBAR_LABEL,
                    FontWeight::MEDIUM,
                ))
            })
            .child(walkthrough_target(targets::CAPTURE));
        let capture = glass_capsule(
            "tb-capture",
            GlassSpec::chrome_pill("tb", palette.raised, Some(palette.line))
                .tint((!playing && !capture_disabled).then(|| palette.q_get.opacity(0.18))),
            capture_inner,
        );

        let left = div()
            .flex_1()
            .flex()
            .items_center()
            .gap(fixed_px(if layout.compact { space::SM } else { space::MD }))
            .child(capture)
            .when(layout.show_first_capsule, |el| {
                el.child(Self::capsule(
                    "tb-cap-records",
                    &palette,
                    div()
                        .child(self.tool_button(
                            "export-all",
                            if has_records {
                                "Export all captures"
                            } else {
                                "Export all captures (no requests yet)"
                            },
                            "Export",
                            IconName::ArrowDownToLine,
                            false,
                            busy || !has_records,
                            None,
                            &palette,
                            |_, cx| common::export_all(cx),
                            cx,
                        ))
                        .child(self.tool_button(
                            "clear-all",
                            if has_records {
                                "Delete all records"
                            } else {
                                "Delete all records (no requests yet)"
                            },
                            "Clear",
                            IconName::Trash,
                            false,
                            busy || !has_records,
                            None,
                            &palette,
                            |window, cx| common::confirm_clear_captures(None, window, cx),
                            cx,
                        )),
                ))
            });

        // --- center: status capsule ------------------------------------------------------
        let dot = palette.capture_dot_color(playing, status == CaptureStatus::Paused);
        // `.status-sep`: color-mix(muted 45%, transparent).
        let sep = || {
            div()
                .flex_none()
                .text_color(palette.muted.opacity(0.45).to_hsla())
                .child(SharedString::from("|"))
        };
        let address_label = if layout.show_address {
            Some(address.clone())
        } else if layout.show_port_only {
            compact_proxy_port(&address)
        } else {
            None
        }
        .filter(|s| !s.is_empty());
        let address_shown = address_label.is_some() && !layout.status_state_only;
        let hidden_items = layout.hidden_items(!address.is_empty());
        let has_overflow = !hidden_items.is_empty();
        if !address_shown {
            self.address_menu_open = false;
        }
        if !has_overflow {
            self.overflow_open = false;
        }
        let has_badges = offline || paused > 0 || filter_active;
        let brand_shown = layout.show_brand && !layout.status_state_only;
        let brand_text_shown = brand_shown && !(has_badges && width <= 1220.0);
        let compact_badges = layout.compact || (has_badges && width <= 1060.0);
        let filtered_fg = if dark {
            palette.selection_icon
        } else {
            palette.accent
        };
        // `.status-paused/.status-stopped .status-state`: warn / danger tint, otherwise `--text`.
        let state_color = match status {
            CaptureStatus::Paused => palette.q_warn,
            CaptureStatus::Stopped | CaptureStatus::Disconnected => palette.danger,
            _ => palette.text,
        };
        let mono = common::mono_font(cx);
        let state_disabled = busy || disconnected;
        let status_capsule = glass_capsule(
            "tb-status",
            GlassSpec::chrome_pill("tb", palette.raised, Some(palette.line_strong)),
            allow_window_drag(div().id("status-capsule"))
                .relative()
                .h(fixed_px(metrics::STATUS_CAPSULE_HEIGHT))
                .max_w(fixed_px(metrics::STATUS_CAPSULE_MAX_WIDTH))
                .flex_shrink(1.)
                .min_w_0()
                .pl(fixed_px(space::LG))
                .pr(fixed_px(if has_badges { space::SM } else { space::LG }))
                .flex()
                .items_center()
                .gap(fixed_px(if compact_badges {
                    space::SM
                } else {
                    space::MD
                }))
                .rounded_full()
                .overflow_hidden()
                .text_size(fixed_px(typography::BASE))
                .tooltip_text(status_aria_label(status, &address, offline))
                .child(
                    // Always reserve the 15px pulse-ring box so toggling capture never shifts siblings.
                    div()
                        .relative()
                        .flex_none()
                        .size(fixed_px(metrics::STATUS_DOT + space::SM))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(playing, |el| {
                            // Pulses only while the app is in the foreground; otherwise a static ring.
                            el.child(crate::components::motion::pulse(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .rounded_full()
                                    .bg(palette.recording_ring().to_hsla()),
                                "tb-rec-ring",
                                Animation::new(Duration::from_millis(motion::SSE_PULSE_MS))
                                    .with_easing(pulsating_between(0.35, 1.0)),
                                0.6,
                                |ring, delta| ring.opacity(delta),
                            ))
                        })
                        .child(
                            div()
                                .size(fixed_px(metrics::STATUS_DOT))
                                .rounded_full()
                                .bg(dot.to_hsla()),
                        ),
                )
                .when(brand_shown, |el| {
                    el.child(crate::components::brand::logo(16.0))
                        .when(brand_text_shown, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text.to_hsla())
                                    .child(SharedString::from("Streamglass")),
                            )
                        })
                })
                .when_some(address_label.filter(|_| address_shown), |el, shown| {
                    // Only the interactive address opts out of dragging; the labels, separators and
                    // empty padding of the capsule keep dragging the window.
                    let address_bounds = self.address_bounds.clone();
                    let tip = format!("{address} — copy or open Proxy settings");
                    el.child(sep()).child(
                        focusable_button_inset(
                            prevent_window_drag(div().id("status-address"))
                                .relative()
                                .flex_none()
                                .cursor_pointer()
                                .rounded_full()
                                .px(fixed_px(space::SM))
                                .py(fixed_px(space::XXS))
                                .font_family(mono.clone())
                                .text_size(fixed_px(typography::STATUS_ADDRESS))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text.to_hsla())
                                .aria_label(tip.clone())
                                .when(self.address_menu_open, |s| s.bg(capsule_active_bg))
                                .hover(move |s| s.bg(capsule_hover_bg))
                                .active(move |s| s.bg(capsule_active_bg))
                                .tooltip_text(tip)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_address_menu(window, cx)
                                })),
                            &palette,
                        )
                        .child(SharedString::from(shown))
                        .child(
                            gpui_kit::canvas(
                                move |bounds, _, _| {
                                    address_bounds.set(Some(bounds));
                                },
                                |_, _, _, _| {},
                            )
                            .absolute()
                            .inset_0(),
                        ),
                    )
                })
                // No orphan `|`: only when something (brand or address) precedes the state label.
                .when(brand_shown || address_shown, |el| el.child(sep()))
                .child(
                    prevent_window_drag(div().id("status-state"))
                        .flex_none()
                        .text_color(state_color.to_hsla())
                        .font_weight(FontWeight::SEMIBOLD)
                        .rounded_full()
                        .px(fixed_px(space::SM))
                        .py(fixed_px(space::XXS))
                        .when(!state_disabled, |el| {
                            focusable_button_inset(
                                el.cursor_pointer()
                                    .aria_label(status.capture_button_aria())
                                    .aria_toggled(if playing {
                                        Toggled::True
                                    } else {
                                        Toggled::False
                                    })
                                    .tooltip_text(format!("{} (⇧⌘P)", status.capture_button_aria()))
                                    .hover(move |s| s.bg(capsule_hover_bg))
                                    .active(move |s| s.bg(capsule_active_bg))
                                    .on_click(|_, _, cx| common::toggle_capture(cx)),
                                &palette,
                            )
                        })
                        .when(state_disabled, |el| el.role(Role::Status))
                        .child(SharedString::from(status.label())),
                )
                .when(has_badges, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(fixed_px(if compact_badges {
                                space::XS
                            } else {
                                space::SM
                            }))
                            .ml_auto()
                            .when(offline, |el| {
                                let tip = "This Mac has no Wi-Fi or Ethernet connection. Phones can't reach the proxy; apps on this Mac still use 127.0.0.1.";
                                el.child(
                                    prevent_window_drag(badge_pill(
                                        "badge-offline",
                                        palette.q_warn,
                                        palette.q_warn,
                                        compact_badges,
                                    ))
                                    .role(Role::Status)
                                    .aria_label("No network")
                                    .child(
                                        Icon::new(IconName::WifiOff)
                                            .size(fixed_px(metrics::ICON_SM))
                                            .text_color(palette.q_warn.to_hsla()),
                                    )
                                    .when(!compact_badges, |el| {
                                        el.child(SharedString::from("No network"))
                                    })
                                    .tooltip_text(tip),
                                )
                            })
                            .when(paused > 0, |el| {
                                let warn_hover =
                                    palette.q_warn.mix(Color::TRANSPARENT, 26.0).to_hsla();
                                let warn_active =
                                    palette.q_warn.mix(Color::TRANSPARENT, 34.0).to_hsla();
                                let tip = format!("Open paused breakpoints ({paused} paused)");
                                el.child(
                                    focusable_button_inset(
                                        prevent_window_drag(badge_pill(
                                            "badge-paused",
                                            palette.q_warn,
                                            palette.q_warn,
                                            compact_badges,
                                        ))
                                        .cursor_pointer()
                                        .aria_label(tip.clone())
                                        .hover(move |s| s.bg(warn_hover))
                                        .active(move |s| s.bg(warn_active))
                                        .tooltip_text(tip)
                                        .on_click(|_, window, cx| {
                                            window.dispatch_action(
                                                OpenPausedBreakpoints.boxed_clone(),
                                                cx,
                                            )
                                        }),
                                        &palette,
                                    )
                                    .child(
                                        Icon::new(IconName::CirclePause)
                                            .size(fixed_px(metrics::ICON_SM))
                                            .text_color(palette.q_warn.to_hsla()),
                                    )
                                    .child(SharedString::from(if compact_badges {
                                        paused.to_string()
                                    } else {
                                        format!("{paused} paused")
                                    })),
                                )
                            })
                            .when(filter_active, |el| {
                                let accent_hover =
                                    palette.accent.mix(Color::TRANSPARENT, 26.0).to_hsla();
                                let accent_active =
                                    palette.accent.mix(Color::TRANSPARENT, 34.0).to_hsla();
                                el.child(
                                    focusable_button_inset(
                                        prevent_window_drag(badge_pill(
                                            "badge-filtered",
                                            filtered_fg,
                                            palette.accent,
                                            compact_badges,
                                        ))
                                        .cursor_pointer()
                                        .aria_label("Filter active — click to clear and close")
                                        .aria_toggled(Toggled::True)
                                        .hover(move |s| s.bg(accent_hover))
                                        .active(move |s| s.bg(accent_active))
                                        .tooltip_text("Filter active — click to clear and close")
                                        .on_click(|_, window, cx| toggle_filter(window, cx)),
                                        &palette,
                                    )
                                    .child(
                                        Icon::new(IconName::Search)
                                            .size(fixed_px(metrics::ICON_SM))
                                            .text_color(filtered_fg.to_hsla()),
                                    )
                                    .when(!compact_badges, |el| {
                                        el.child(SharedString::from("Filtered"))
                                    }),
                                )
                            }),
                    )
                })
                .child(walkthrough_target(targets::ADDRESS)),
        );

        // --- right group ------------------------------------------------------------------
        let right = div()
            .flex_1()
            .flex()
            .items_center()
            .justify_end()
            .gap(fixed_px(if layout.compact { space::SM } else { space::MD }))
            .child(Self::capsule(
                "tb-cap-search",
                &palette,
                div()
                    .child(self.tool_button(
                        "filter",
                        "Filter requests (⌘F)",
                        "Filter",
                        IconName::Search,
                        filter_open || filter_active,
                        false,
                        filter_active.then_some(palette.accent),
                        &palette,
                        toggle_filter,
                        cx,
                    ))
                    .child(self.tool_button(
                        "commands",
                        "Command palette (⌘K)",
                        "Commands",
                        IconName::Command,
                        false,
                        false,
                        None,
                        &palette,
                        dispatch(OpenCommandPalette),
                        cx,
                    )),
            ))
            .child(Self::capsule(
                "tb-cap-rules",
                &palette,
                div()
                    .relative()
                    .child(self.tool_button(
                        "breakpoints",
                        if paused > 0 {
                            format!("Breakpoint rules ({paused} paused)")
                        } else {
                            "Breakpoint rules".to_string()
                        },
                        "Breakpoints",
                        IconName::CirclePause,
                        false,
                        false,
                        (paused > 0).then_some(palette.q_warn),
                        &palette,
                        dispatch(OpenBreakpoints),
                        cx,
                    ))
                    .child(self.tool_button(
                        "scripts",
                        "JavaScript hooks",
                        "Scripts",
                        IconName::CodeXml,
                        false,
                        false,
                        None,
                        &palette,
                        dispatch(OpenScripts),
                        cx,
                    ))
                    .child(self.tool_button(
                        "tools",
                        "Tools",
                        "Tools",
                        IconName::Toolbox,
                        false,
                        false,
                        None,
                        &palette,
                        dispatch(OpenTools),
                        cx,
                    ))
                    .child(walkthrough_target(targets::RULES)),
            ))
            .child(Self::capsule(
                "tb-cap-app",
                &palette,
                div()
                    .relative()
                    .child(self.tool_button(
                        "settings",
                        "Settings (⌘,)",
                        "Settings",
                        IconName::Settings,
                        false,
                        false,
                        None,
                        &palette,
                        dispatch(OpenSettings),
                        cx,
                    ))
                    .when(layout.show_tour_and_theme, |el| {
                        el.child(self.tool_button(
                            "tour",
                            "Welcome tour",
                            "Tour",
                            IconName::CircleQuestionMark,
                            false,
                            false,
                            None,
                            &palette,
                            dispatch(ShowWelcomeTour),
                            cx,
                        ))
                        .child(self.tool_button(
                            "theme",
                            if dark {
                                "Use light theme"
                            } else {
                                "Use dark theme"
                            },
                            theme.toggle_label(),
                            if dark { IconName::Sun } else { IconName::Moon },
                            false,
                            false,
                            None,
                            &palette,
                            dispatch(ToggleTheme),
                            cx,
                        ))
                    })
                    .when(has_overflow, |el| {
                        let entity = cx.entity().downgrade();
                        let overflow_bounds = self.overflow_bounds.clone();
                        el.child(
                            self.tool_button(
                                "tb-overflow",
                                "More toolbar actions",
                                "More",
                                IconName::Ellipsis,
                                self.overflow_open,
                                false,
                                None,
                                &palette,
                                move |window, cx| {
                                    let _ = entity.update(cx, |this, cx| {
                                        this.toggle_overflow_menu(window, cx);
                                    });
                                },
                                cx,
                            )
                            .child(
                                gpui_kit::canvas(
                                    move |bounds, _, _| {
                                        overflow_bounds.set(Some(bounds));
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            ),
                        )
                    })
                    .child(walkthrough_target(targets::MORE)),
            ));

        let address_popover = self.render_address_menu(&address, &mono, &palette, cx);
        let overflow_popover = self.render_overflow_menu(
            &hidden_items,
            &address,
            dark,
            busy,
            has_records,
            &mono,
            &palette,
            cx,
        );

        // The ENTIRE 52px header (`window_header_frame`), including the empty padding below the
        // `streamglass | IP | Recording` capsule and its non-interactive labels, starts a window
        // move on press + drag and zooms on double-click. `WorkbenchRoot` hooks the window root
        // with `window_drag_root`, so dragging straight down out of the bar keeps moving it.
        window_header_frame("toolbar", metrics::TOOLBAR_HEIGHT, &palette)
            .gap(fixed_px(if layout.compact { space::SM } else { space::LG }))
            .pl(fixed_px(if fullscreen {
                metrics::TITLEBAR_INSET_LEFT_FULLSCREEN
            } else {
                metrics::TITLEBAR_INSET_LEFT
            }))
            .pr(fixed_px(layout.trailing_inset()))
            .child(glass_scope_begin("tb"))
            .child(left)
            .child(status_capsule)
            .child(right)
            .child(glass_scope_sweep("tb"))
            .children(address_popover)
            .children(overflow_popover)
    }
}

fn badge_pill(
    id: &'static str,
    fg: Color,
    tone: Color,
    compact: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .h(fixed_px(22.))
        .flex()
        .flex_none()
        .items_center()
        .gap(fixed_px(space::XS))
        .px(fixed_px(if compact { space::SM } else { space::MD }))
        .rounded_full()
        .border_1()
        .border_color(tone.mix(Color::TRANSPARENT, 30.0).to_hsla())
        .text_size(fixed_px(typography::BADGE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg.to_hsla())
        .bg(tone.mix(Color::TRANSPARENT, 16.0).to_hsla())
}

/// Toolbar Filter button / "Filtered" badge (`filterOpen||filterActive ? closeFilter() : openFilter()`).
pub fn toggle_filter(window: &mut Window, cx: &mut App) {
    let store = crate::store(cx);
    let (open, active) = {
        let s = store.read(cx);
        (s.filters.search.open, search_filter_active(s))
    };
    if open || active {
        common::update_store(cx, false, |s, _| close_filter(s));
    } else {
        window.dispatch_action(FocusSearch.boxed_clone(), cx);
    }
}

/// `closeFilter`: clear the text and extra conditions, then close the bar.
pub fn close_filter(store: &mut AppStore) {
    let search = &mut store.filters.search;
    search.text.clear();
    search.conditions.clear();
    search.clear_results();
    search.open = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_breakpoints_match_toolbar_css() {
        let wide = ToolbarLayout::for_width(1480.);
        assert!(
            wide.show_address
                && !wide.show_port_only
                && wide.show_brand
                && wide.show_tour_and_theme
                && wide.show_first_capsule
        );
        assert!(!wide.compact);
        let mid = ToolbarLayout::for_width(1180.);
        assert!(!mid.show_address && mid.show_port_only && mid.show_brand);
        assert!(ToolbarLayout::for_width(1181.).show_address);
        let no_brand = ToolbarLayout::for_width(980.);
        assert!(!no_brand.show_brand && !no_brand.show_port_only);
        assert!(ToolbarLayout::for_width(860.).compact);
        let narrow = ToolbarLayout::for_width(760.);
        assert!(!narrow.show_tour_and_theme && narrow.status_state_only);
        assert!(!ToolbarLayout::for_width(680.).show_first_capsule);
    }

    #[test]
    fn compact_proxy_port_extracts_numeric_port() {
        assert_eq!(
            compact_proxy_port("127.0.0.1:8899").as_deref(),
            Some(":8899")
        );
        assert_eq!(compact_proxy_port("[::1]:9090").as_deref(), Some(":9090"));
        assert_eq!(compact_proxy_port("127.0.0.1"), None);
        assert_eq!(compact_proxy_port("host:abc"), None);
    }

    #[test]
    fn menu_navigation_skips_disabled_items_and_wraps() {
        assert_eq!(next_enabled_index(&[false, false], None, true), None);
        assert_eq!(
            next_enabled_index(&[false, true, true], None, true),
            Some(1)
        );
        assert_eq!(
            next_enabled_index(&[true, false, true], Some(0), true),
            Some(2)
        );
        assert_eq!(
            next_enabled_index(&[true, false, true], Some(0), false),
            Some(2)
        );
        assert_eq!(
            next_enabled_index(&[true, false, true], Some(2), true),
            Some(0)
        );
    }

    #[test]
    fn status_label_mentions_address_and_network() {
        assert_eq!(
            status_aria_label(CaptureStatus::Recording, "127.0.0.1:9090", false),
            "Streamglass, Recording, listening on 127.0.0.1:9090"
        );
        assert_eq!(
            status_aria_label(CaptureStatus::Stopped, "", true),
            "Streamglass, Stopped, no network"
        );
    }

    #[test]
    fn close_filter_clears_text_conditions_and_closes() {
        let mut store = AppStore::default();
        store.filters.search.open = true;
        store.filters.search.text = "token".into();
        store.filters.search.add_condition();
        assert!(search_filter_active(&store));
        close_filter(&mut store);
        assert!(!store.filters.search.open && !search_filter_active(&store));
        assert!(store.filters.search.matching_ids.is_none());
    }

    #[test]
    fn hidden_items_match_responsive_breakpoints() {
        assert!(
            ToolbarLayout::for_width(1480.)
                .hidden_items(true)
                .is_empty()
        );
        assert!(
            ToolbarLayout::for_width(1181.)
                .hidden_items(true)
                .is_empty()
        );

        assert!(
            ToolbarLayout::for_width(1180.)
                .hidden_items(true)
                .is_empty()
        );
        assert_eq!(
            ToolbarLayout::for_width(980.).hidden_items(true),
            vec![OverflowItem::ProxyAddress]
        );
        assert!(
            ToolbarLayout::for_width(980.)
                .hidden_items(false)
                .is_empty()
        );

        assert_eq!(
            ToolbarLayout::for_width(760.).hidden_items(true),
            vec![
                OverflowItem::Tour,
                OverflowItem::Theme,
                OverflowItem::ProxyAddress
            ]
        );
        assert_eq!(
            ToolbarLayout::for_width(760.).hidden_items(false),
            vec![OverflowItem::Tour, OverflowItem::Theme]
        );

        assert_eq!(
            ToolbarLayout::for_width(680.).hidden_items(true),
            vec![
                OverflowItem::Export,
                OverflowItem::Clear,
                OverflowItem::Tour,
                OverflowItem::Theme,
                OverflowItem::ProxyAddress,
            ]
        );
    }
}
