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

use std::time::Duration;

use crate::zoom::{self, fixed_px, px};
use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, Animation, App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div, pulsating_between,
};

use super::common::{self, TooltipText as _, icon};
use crate::actions::{
    FocusSearch, OpenBreakpoints, OpenCommandPalette, OpenScripts, OpenSettings, OpenTools,
    ShowWelcomeTour, ToggleTheme,
};
use crate::bridge::{SettingsSection, UtilityWindowRoute};
use crate::components::{
    GlassSpec, allow_window_drag, expand_icon_button, expand_icon_button_glass, glass,
    glass_capsule, glass_scope_begin, glass_scope_sweep, prevent_window_drag, window_header_frame,
};
use crate::overlays::walkthrough::{targets, walkthrough_target};
use crate::state::{AppStore, CaptureStatus, StoreEvent};
use crate::theme::{
    ActiveStreamglassTheme, StreamglassPalette, ThemeMode, metrics, motion, typography,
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
            _subscription: subscription,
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
        label: &'static str,
        text: &'static str,
        glyph: IconName,
        active: bool,
        disabled: bool,
        dot: bool,
        palette: &StreamglassPalette,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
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
                el.on_click(move |_, window, cx| on_click(window, cx))
            })
            .when(dot, |el| {
                el.child(
                    div()
                        .absolute()
                        .top(px(4.))
                        .right(px(5.))
                        .size(px(6.))
                        .rounded_full()
                        .bg(palette.accent.to_hsla()),
                )
            })
            .when(!disabled, |el| {
                el.children(self.hover.render_label(
                    id,
                    text,
                    5.0,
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
                .gap(px(2.))
                .p(px(3.))
                .rounded_full(),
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
            .px(px(9.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded_full()
            .when(capture_hovered, |el| {
                el.bg(if glass_active {
                    palette
                        .text
                        .opacity(if dark { 0.09 } else { 0.07 })
                        .to_hsla()
                } else {
                    palette.hover.to_hsla()
                })
            })
            .text_color(capture_color.to_hsla())
            .tooltip_text(format!("{} (⌘⇧P)", status.capture_button_aria()))
            .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
                this.set_hovered("capture", *hovered && !capture_disabled, window, cx);
            }))
            .when(!capture_disabled, |el| {
                el.cursor_pointer()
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
                    6.0,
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
            .gap(px(if layout.compact { 6. } else { 8. }))
            .child(capture)
            .when(layout.show_first_capsule, |el| {
                el.child(Self::capsule(
                    "tb-cap-records",
                    &palette,
                    div()
                        .child(self.tool_button(
                            "export-all",
                            "Export all captures",
                            "Export",
                            IconName::ArrowDownToLine,
                            false,
                            busy || !has_records,
                            false,
                            &palette,
                            |_, cx| common::export_all(cx),
                            cx,
                        ))
                        .child(self.tool_button(
                            "clear-all",
                            "Delete all records",
                            "Clear",
                            IconName::Trash,
                            false,
                            busy || !has_records,
                            false,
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
        let brand_shown = layout.show_brand && !layout.status_state_only;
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
                .pl(px(14.))
                .pr(px(if offline || paused > 0 || filter_active {
                    6.
                } else {
                    14.
                }))
                .flex()
                .items_center()
                .gap(px(8.))
                .rounded_full()
                .overflow_hidden()
                .tooltip_text(status_aria_label(status, &address, offline))
                .child(
                    // 9px dot; recording adds an animated pulse ring of `--q-get` at 22%.
                    div()
                        .relative()
                        .flex_none()
                        .size(px(metrics::STATUS_DOT + if playing { 6. } else { 0. }))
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
                    el.child(sep()).child(
                        prevent_window_drag(div().id("status-address"))
                            .flex_none()
                            .cursor_pointer()
                            .font_family(mono.clone())
                            .text_size(px(typography::STATUS_ADDRESS))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text.to_hsla())
                            .tooltip_text("Proxy address. Open Proxy settings")
                            .on_click(|_, _, cx| {
                                common::route(
                                    UtilityWindowRoute::Settings {
                                        section: Some(SettingsSection::Proxy),
                                    },
                                    cx,
                                )
                            })
                            .child(SharedString::from(address.clone())),
                    )
                })
                // No orphan `|`: only when something (brand or address) precedes the state label.
                .when(brand_shown || address_shown, |el| el.child(sep()))
                .child(
                    prevent_window_drag(div().id("status-state"))
                        .flex_none()
                        .text_color(state_color.to_hsla())
                        .font_weight(FontWeight::SEMIBOLD)
                        .rounded(px(4.))
                        .px(px(4.))
                        .when(!state_disabled, |el| {
                            el.cursor_pointer()
                                .hover(|s| s.bg(palette.hover.to_hsla()))
                                .on_click(|_, _, cx| common::toggle_capture(cx))
                        })
                        .child(SharedString::from(status.label())),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(6.))
                        .ml_auto()
                        .when(offline, |el| {
                            el.child(
                                prevent_window_drag(badge("badge-offline", palette.q_warn, &palette))
                                    .child(icon(IconName::WifiOff, 12., palette.q_warn))
                                    .child(SharedString::from("No network"))
                                    .tooltip_text("This Mac has no Wi-Fi or Ethernet connection. Phones can't reach the proxy; apps on this Mac still use 127.0.0.1."),
                            )
                        })
                        .when(paused > 0, |el| {
                            el.child(
                                prevent_window_drag(badge("badge-paused", palette.q_warn, &palette))
                                    .cursor_pointer()
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(OpenBreakpoints.boxed_clone(), cx)
                                    })
                                    .child(SharedString::from(format!("{paused} paused"))),
                            )
                        })
                        .when(filter_active, |el| {
                            el.child(
                                prevent_window_drag(badge(
                                    "badge-filtered",
                                    palette.accent,
                                    &palette,
                                ))
                                .cursor_pointer()
                                .tooltip_text("A filter is hiding some requests")
                                .on_click(|_, window, cx| toggle_filter(window, cx))
                                .child(SharedString::from("Filtered")),
                            )
                        }),
                )
                .child(walkthrough_target(targets::ADDRESS)),
        );

        // --- right group ------------------------------------------------------------------
        let right = div()
            .flex_1()
            .flex()
            .items_center()
            .justify_end()
            .gap(px(if layout.compact { 6. } else { 8. }))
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
                        filter_active,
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
                        false,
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
                        "Breakpoint rules",
                        "Breakpoints",
                        IconName::ListFilter,
                        false,
                        false,
                        false,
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
                        false,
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
                        false,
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
                        "Settings",
                        "Settings",
                        IconName::Settings,
                        false,
                        false,
                        false,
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
                            false,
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
                            false,
                            &palette,
                            dispatch(ToggleTheme),
                            cx,
                        ))
                    })
                    .child(walkthrough_target(targets::MORE)),
            ));

        // The ENTIRE 52px header (`window_header_frame`), including the empty padding below the
        // `streamglass | IP | Recording` capsule and its non-interactive labels, starts a window
        // move on press + drag and zooms on double-click. `WorkbenchRoot` hooks the window root
        // with `window_drag_root`, so dragging straight down out of the bar keeps moving it.
        window_header_frame("toolbar", metrics::TOOLBAR_HEIGHT, &palette)
            .gap(px(if layout.compact { 6. } else { 12. }))
            .pl(fixed_px(if fullscreen {
                metrics::TITLEBAR_INSET_LEFT_FULLSCREEN
            } else {
                metrics::TITLEBAR_INSET_LEFT
            }))
            .pr(px(layout.trailing_inset()))
            .child(glass_scope_begin("tb"))
            .child(left)
            .child(status_capsule)
            .child(right)
            .child(glass_scope_sweep("tb"))
    }
}

fn badge(
    id: &'static str,
    tone: crate::theme::Color,
    palette: &StreamglassPalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let _ = palette;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(4.))
        .px(px(10.))
        .py(px(3.))
        .rounded_full()
        .text_size(px(typography::BADGE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tone.to_hsla())
        .bg(tone.mix(crate::theme::Color::TRANSPARENT, 16.0).to_hsla())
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
    search.matching_ids = None;
    search.searching = false;
    search.warning = None;
    search.error = None;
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
}
