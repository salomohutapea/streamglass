//! Main-window toolbar (`F/Toolbar.tsx:39-82`, `F/toolbar.css`). It doubles as the macOS title
//! bar: 52px tall, hidden-inset traffic lights at (16, 20), 84px left inset (16px in full screen).
//!
//! Layout is the 3-column grid `minmax(max-content,1fr) minmax(0,auto) minmax(max-content,1fr)`:
//! - left: round capture button (Start/Pause/Resume, ⌘⇧P) + capsule {Export, Clear};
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
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, Anchor, Animation, AnyElement, App, AppContext as _, Bounds, Context, Entity,
    FocusHandle, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, MouseDownEvent,
    ParentElement as _, Pixels, Render, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, anchored, deferred, div, point, pulsating_between,
};

use super::common::{self, TooltipText as _, icon};
use super::device_switcher::DeviceSwitcher;
use super::panels::SectionHeader;
use crate::actions::{
    FocusSearch, OpenBreakpoints, OpenCommandPalette, OpenScripts, OpenSettings, OpenTools,
    ShowWelcomeTour, ToggleTheme,
};
use crate::components::{
    GlassSpec, allow_window_drag, expand_icon_button, expand_icon_button_glass, fade_in, glass,
    glass_capsule, glass_scope_begin, glass_scope_sweep, prevent_window_drag, window_header_frame,
};
use crate::overlays::walkthrough::{targets, walkthrough_target};
use crate::state::{AppStore, CaptureStatus, StoreEvent};
use crate::theme::{
    ActiveStreamglassTheme, Color, Platform, StreamglassPalette, ThemeMode, alpha, metrics, motion,
    radii, space, typography,
};

/// Which toolbar pieces are visible at a window width (`toolbar.css` breakpoints).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolbarLayout {
    pub show_address: bool,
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
        Self {
            show_address: width > metrics::HIDE_PROXY_ADDRESS_AT,
            show_brand: width > metrics::HIDE_BRAND_AT,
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
        if has_address && (!self.show_address || self.status_state_only) {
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
    address_menu_focus: FocusHandle,
    overflow_menu_focus: FocusHandle,
    restore_focus: Option<FocusHandle>,
    address_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    overflow_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    device_switcher: Entity<DeviceSwitcher>,
    /// Tools of the device section in view; `None` on Network and without the device app.
    section_header: Option<SectionHeader>,
    _section_subscription: Option<Subscription>,
    _subscription: Subscription,
}

impl Toolbar {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        crate::components::motion::track_window_activity(window, cx);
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
            address_menu_focus: cx.focus_handle(),
            overflow_menu_focus: cx.focus_handle(),
            restore_focus: None,
            address_bounds: Rc::new(Cell::new(None)),
            overflow_bounds: Rc::new(Cell::new(None)),
            device_switcher: cx.new(DeviceSwitcher::new),
            section_header: None,
            _section_subscription: None,
            _subscription: subscription,
        }
    }

    /// Show `header`'s tools in place of the proxy tools; `None` brings the proxy tools back.
    pub fn set_section_header(&mut self, header: Option<SectionHeader>, cx: &mut Context<Self>) {
        if self.section_header.as_ref().map(SectionHeader::id)
            == header.as_ref().map(SectionHeader::id)
        {
            return;
        }
        self._section_subscription = header.as_ref().map(|h| h.observe(cx));
        self.section_header = header;
        cx.notify();
    }

    /// Device-first shell switcher shown at the start of the toolbar while the shell is on.
    pub fn device_switcher(&self) -> &Entity<DeviceSwitcher> {
        &self.device_switcher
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
        self.overflow_menu_focus.focus(window, cx);
        cx.notify();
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
            palette.muted.opacity(0.5)
        } else if active {
            palette.accent
        } else if glass_active {
            palette.text
        } else {
            palette.text_secondary
        };
        let dark = ActiveStreamglassTheme::mode(cx).is_dark();
        let press_bg = if glass_active {
            palette
                .text
                .opacity(if dark { 0.16 } else { 0.13 })
                .to_hsla()
        } else {
            palette.selection.opacity(0.6).to_hsla()
        };
        // `expand_icon_button*` already opts the button out of window dragging.
        let button = if glass_active {
            expand_icon_button_glass(id, glyph, color, active, hovered, disabled, dark, palette)
        } else {
            expand_icon_button(id, glyph, color, active, hovered, disabled, palette)
        };
        button
            .tooltip_text(label)
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.set_hovered(id, *hovered && !disabled, window, cx);
            }))
            .when(!disabled, |el| {
                el.active(move |s| s.bg(press_bg))
                    .on_click(move |_, window, cx| on_click(window, cx))
            })
            .when_some(dot, |el, dot_color| {
                el.child(
                    div()
                        .absolute()
                        .top(px(space::XS))
                        .right(px(space::XS))
                        .size(px(space::SM))
                        .rounded_full()
                        .bg(dot_color.to_hsla()),
                )
            })
            .when(!disabled, |el| {
                el.children(self.hover.render_label(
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
                .gap(px(space::XXS))
                // 3px padding puts a 28px tool button centered inside a 34px capsule matching STATUS_CAPSULE_HEIGHT.
                .p(px(3.))
                .rounded_full(),
        )
    }

    fn popup_panel(
        &self,
        id: &'static str,
        width: f32,
        focus: &FocusHandle,
        trigger_bounds: Option<Bounds<Pixels>>,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui_kit::Div> {
        div()
            .id(id)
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
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified() && event.keystroke.key == "escape" {
                    this.close_menus(Some(window), true, cx);
                    cx.stop_propagation();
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
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::MD))
            .py(px(space::SM))
            .rounded(px(radii::COLUMN_MENU_ITEM))
            .text_color(fg.to_hsla())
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
        let panel = self
            .popup_panel(
                "tb-address-menu",
                260.0,
                &self.address_menu_focus,
                Some(target),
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
                "Open Proxy settings…",
                None,
                None,
                true,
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

        let mut panel = self.popup_panel(
            "tb-overflow-menu",
            232.0,
            &self.overflow_menu_focus,
            Some(target),
            palette,
            cx,
        );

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
                    "Open Proxy settings…",
                    None,
                    None,
                    true,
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
            shell,
            platform,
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
                s.device_shell_enabled(),
                s.shell_platform(),
            )
        };
        let section_header = self.section_header.clone().filter(|_| shell);
        let device_page = section_header.is_some();
        let accent = palette.platform(platform);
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
            palette.muted.opacity(0.5)
        } else if playing {
            palette.text
        } else {
            palette.q_get
        };
        let capture_inner = prevent_window_drag(div().id("capture"))
            .relative()
            .h(px(metrics::CAPTURE_BUTTON_SIZE))
            .min_w(px(metrics::CAPTURE_BUTTON_SIZE))
            // Optical horizontal padding centering the 17px icon in the 36px circular capture CTA.
            .px(px(9.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .when(capture_hovered, |el| el.bg(capsule_hover_bg))
            .text_color(capture_color.to_hsla())
            .tooltip_text(format!("{} (⌘⇧P)", status.capture_button_aria()))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.set_hovered("capture", *hovered && !capture_disabled, window, cx);
            }))
            .when(!capture_disabled, |el| {
                el.cursor_pointer()
                    .active(move |s| s.bg(capsule_active_bg))
                    .on_click(|_, _, cx| common::toggle_capture(cx))
            })
            .child(icon(
                if playing {
                    IconName::Pause
                } else {
                    IconName::Play
                },
                metrics::CAPTURE_ICON,
                capture_color,
            ))
            .when(!capture_disabled, |el| {
                el.children(self.hover.render_label(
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
            .gap(px(if layout.compact { space::SM } else { space::MD }))
            .when(shell, |el| {
                self.device_switcher
                    .update(cx, |d, cx| d.set_compact(layout.compact, cx));
                el.child(self.device_switcher.clone())
            })
            .when(!device_page, |el| el.child(capture))
            .when(layout.show_first_capsule && !device_page, |el| {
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
        let address_shown = !address.is_empty() && layout.show_address && !layout.status_state_only;
        let hidden_items: Vec<OverflowItem> = layout
            .hidden_items(!address.is_empty())
            .into_iter()
            .filter(|item| !device_page || matches!(item, OverflowItem::Tour | OverflowItem::Theme))
            .collect();
        let has_overflow = !hidden_items.is_empty();
        if !address_shown {
            self.address_menu_open = false;
        }
        if !has_overflow {
            self.overflow_open = false;
        }
        let brand_shown = layout.show_brand && !layout.status_state_only;
        let has_badges = offline || paused > 0 || filter_active;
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
                .h(px(metrics::STATUS_CAPSULE_HEIGHT))
                .max_w(px(metrics::STATUS_CAPSULE_MAX_WIDTH))
                .flex_shrink(1.)
                .min_w_0()
                .pl(px(space::LG))
                .pr(px(if has_badges { space::SM } else { space::LG }))
                .flex()
                .items_center()
                .gap(px(space::MD))
                .rounded_full()
                .overflow_hidden()
                .tooltip_text(status_aria_label(status, &address, offline))
                .child(
                    // 9px dot; recording adds an animated pulse ring of `--q-get` at 22%.
                    div()
                        .relative()
                        .flex_none()
                        .size(px(metrics::STATUS_DOT + if playing { space::SM } else { 0. }))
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
                                    .with_easing(pulsating_between(0.25, 1.0)),
                                0.6,
                                |ring, delta| ring.opacity(delta),
                            ))
                        })
                        .child(div().size(px(metrics::STATUS_DOT)).rounded_full().bg(dot.to_hsla())),
                )
                .when(brand_shown, |el| {
                    el.child(crate::components::brand::logo(16.0)).child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text.to_hsla())
                            .child(SharedString::from("Streamglass")),
                    )
                })
                .when(address_shown, |el| {
                    // Only the interactive address opts out of dragging; the labels, separators and
                    // empty padding of the capsule keep dragging the window.
                    let address_bounds = self.address_bounds.clone();
                    el.child(sep()).child(
                        prevent_window_drag(div().id("status-address"))
                            .relative()
                            .flex_none()
                            .cursor_pointer()
                            .rounded_full()
                            .px(px(space::SM))
                            .py(px(space::XXS))
                            .font_family(mono.clone())
                            .text_size(px(typography::STATUS_ADDRESS))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text.to_hsla())
                            .when(self.address_menu_open, |s| s.bg(capsule_active_bg))
                            .hover(move |s| s.bg(capsule_hover_bg))
                            .active(move |s| s.bg(capsule_active_bg))
                            .tooltip_text("Proxy address — copy or open Proxy settings")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.toggle_address_menu(window, cx)),
                            )
                            .child(SharedString::from(address.clone()))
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
                        .px(px(space::SM))
                        .py(px(space::XXS))
                        .when(!state_disabled, |el| {
                            el.cursor_pointer()
                                .tooltip_text(format!("{} (⌘⇧P)", status.capture_button_aria()))
                                .hover(move |s| s.bg(capsule_hover_bg))
                                .active(move |s| s.bg(capsule_active_bg))
                                .on_click(|_, _, cx| common::toggle_capture(cx))
                        })
                        .child(SharedString::from(status.label())),
                )
                .when(has_badges, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(space::SM))
                            .ml_auto()
                            .when(offline, |el| {
                                el.child(
                                    prevent_window_drag(badge(
                                        "badge-offline",
                                        palette.q_warn,
                                        &palette,
                                    ))
                                    .child(icon(IconName::WifiOff, 12., palette.q_warn))
                                    .child(SharedString::from("No network"))
                                    .tooltip_text("This Mac has no Wi-Fi or Ethernet connection. Phones can't reach the proxy; apps on this Mac still use 127.0.0.1."),
                                )
                            })
                            .when(paused > 0, |el| {
                                let warn_hover = palette.q_warn.mix(Color::TRANSPARENT, 26.0).to_hsla();
                                let warn_active = palette.q_warn.mix(Color::TRANSPARENT, 34.0).to_hsla();
                                el.child(
                                    prevent_window_drag(badge(
                                        "badge-paused",
                                        palette.q_warn,
                                        &palette,
                                    ))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(warn_hover))
                                    .active(move |s| s.bg(warn_active))
                                    .tooltip_text("Open paused breakpoints")
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(OpenBreakpoints.boxed_clone(), cx)
                                    })
                                    .child(SharedString::from(format!("{paused} paused"))),
                                )
                            })
                            .when(filter_active, |el| {
                                let accent_hover = palette.accent.mix(Color::TRANSPARENT, 26.0).to_hsla();
                                let accent_active = palette.accent.mix(Color::TRANSPARENT, 34.0).to_hsla();
                                el.child(
                                    prevent_window_drag(badge(
                                        "badge-filtered",
                                        palette.accent,
                                        &palette,
                                    ))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(accent_hover))
                                    .active(move |s| s.bg(accent_active))
                                    .tooltip_text("Filter active — click to clear and close")
                                    .on_click(|_, window, cx| toggle_filter(window, cx))
                                    .child(SharedString::from("Filtered")),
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
            .gap(px(if layout.compact { space::SM } else { space::MD }))
            .child(Self::capsule(
                "tb-cap-search",
                &palette,
                div()
                    .when(!device_page, |el| {
                        el.child(self.tool_button(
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
                    })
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
            .when(!device_page, |el| {
                el.child(Self::capsule(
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
                            IconName::ListFilter,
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
            })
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

        let center: AnyElement = match &section_header {
            Some(header) => prevent_window_drag(div().id("tb-section-tools"))
                .flex_shrink(1.)
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(px(space::XS))
                .children(header.tools(&palette, &accent, window, cx))
                .into_any_element(),
            None => status_capsule.into_any_element(),
        };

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
            .gap(px(if layout.compact { space::SM } else { space::LG }))
            .pl(fixed_px(if fullscreen {
                metrics::TITLEBAR_INSET_LEFT_FULLSCREEN
            } else {
                metrics::TITLEBAR_INSET_LEFT
            }))
            .pr(px(layout.trailing_inset()))
            .child(glass_scope_begin("tb"))
            .when(platform != Platform::Neutral, |el| {
                el.border_t_2().border_color(accent.accent.to_hsla())
            })
            .child(left)
            .child(center)
            .child(right)
            .child(glass_scope_sweep("tb"))
            .children(address_popover)
            .children(overflow_popover)
    }
}

fn badge(
    id: &'static str,
    tone: Color,
    palette: &StreamglassPalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let _ = palette;
    div()
        .id(id)
        .h(px(22.))
        .flex()
        .flex_none()
        .items_center()
        .gap(px(space::XS))
        .px(px(space::MD))
        .rounded_full()
        .border_1()
        .border_color(tone.mix(Color::TRANSPARENT, 30.0).to_hsla())
        .text_size(px(typography::BADGE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tone.to_hsla())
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
                && wide.show_brand
                && wide.show_tour_and_theme
                && wide.show_first_capsule
        );
        assert!(!wide.compact);
        assert!(!ToolbarLayout::for_width(1180.).show_address);
        assert!(ToolbarLayout::for_width(1181.).show_address);
        assert!(!ToolbarLayout::for_width(980.).show_brand);
        assert!(ToolbarLayout::for_width(860.).compact);
        let narrow = ToolbarLayout::for_width(760.);
        assert!(!narrow.show_tour_and_theme && narrow.status_state_only);
        assert!(!ToolbarLayout::for_width(680.).show_first_capsule);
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

        assert_eq!(
            ToolbarLayout::for_width(1180.).hidden_items(true),
            vec![OverflowItem::ProxyAddress]
        );
        assert!(
            ToolbarLayout::for_width(1180.)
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
