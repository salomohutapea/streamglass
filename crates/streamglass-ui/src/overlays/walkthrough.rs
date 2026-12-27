//! Walkthrough (`Walkthrough.tsx`, `walkthrough-steps.mjs`, `walkthrough.css`, spec §3.J).
//!
//! A tooltip tour over the real interface. Views report their on-screen bounds with
//! [`register_walkthrough_target`] (or by adding a [`walkthrough_target`] marker inside the
//! control); a stop whose targets were not painted in the latest frame is skipped. The
//! spotlight (8px radius, accent ring, `walkthrough_dim` around it) covers every target of the
//! stop and the 312px tip goes to the first side with room. ←/→ step, Esc / Done / a click
//! outside the tip end it. While open, the window re-measures every 120ms.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::zoom::{self, px};
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, Bounds, BoxShadow, Context, FontWeight, Global,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Pixels,
    SharedString, Styled as _, Window, canvas, div, ease_out_quint, point, pulsating_between,
};

use super::OverlayHost;
use super::onboarding;
use crate::theme::{metrics, motion, radii, space, typography};
use crate::windows::ui;

/// Re-measure cadence while the walkthrough is open.
pub const MEASURE_EVERY: Duration = Duration::from_millis(120);
/// Tip height used for placement before layout (title + two text lines + footer).
const TIP_HEIGHT_ESTIMATE: f32 = 150.0;

/// Target ids views register (the reference's `data-tour` / class selectors).
pub mod targets {
    /// Capture start/pause control.
    pub const CAPTURE: &str = "capture";
    /// Proxy address pill in the toolbar.
    pub const ADDRESS: &str = "address";
    /// Sidebar devices section.
    pub const SIDEBAR_DEVICES: &str = "sidebar-devices";
    /// Sidebar applications section.
    pub const SIDEBAR_APPLICATIONS: &str = "sidebar-applications";
    /// Sidebar domains section.
    pub const SIDEBAR_DOMAINS: &str = "sidebar-domains";
    /// Traffic filter bar.
    pub const FILTERS: &str = "traffic-filters";
    /// Traffic capture table.
    pub const TABLE: &str = "traffic-table";
    /// Read-only request/response inspector pane.
    pub const INSPECTOR: &str = "inspector";
    /// Rules / traffic mutation controls.
    pub const RULES: &str = "rules";
    /// Toolbar overflow / more menu.
    pub const MORE: &str = "more";
}

/// Static copy and target configuration for one walkthrough step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkthroughStop {
    /// Stable identifier for the stop.
    pub id: &'static str,
    /// Target ids spotlighted together by this stop.
    pub targets: &'static [&'static str],
    /// Needs the sidebar held expanded.
    pub sidebar: bool,
    /// Tip heading.
    pub title: &'static str,
    /// Tip body copy when captures exist.
    pub text: &'static str,
    /// Text used while there are no captures.
    pub empty_text: Option<&'static str>,
}

/// Ordered walkthrough stops shown during the interface tour.
pub const STOPS: [WalkthroughStop; 9] = [
    WalkthroughStop {
        id: "capture",
        targets: &[targets::CAPTURE],
        sidebar: false,
        title: "Capture",
        text: "Start, pause or resume capture. Paused traffic passes straight through: nothing \
               is recorded and no rule or breakpoint applies.",
        empty_text: None,
    },
    WalkthroughStop {
        id: "address",
        targets: &[targets::ADDRESS],
        sidebar: false,
        title: "Proxy address",
        text: "Point a device or app at this address; click it to copy the address or shell \
               exports, or open Proxy settings. The state next to it also toggles capture.",
        empty_text: None,
    },
    WalkthroughStop {
        id: "devices",
        targets: &[targets::SIDEBAR_DEVICES],
        sidebar: true,
        title: "Devices",
        text: "Connect this Mac, a simulator or a phone. A new phone asks for your approval \
               once. Click a device to show only its traffic.",
        empty_text: None,
    },
    WalkthroughStop {
        id: "browse",
        targets: &[targets::SIDEBAR_APPLICATIONS, targets::SIDEBAR_DOMAINS],
        sidebar: true,
        title: "Applications and domains",
        text: "Narrow the list by app or host. Right-click a host to enable SSL inspection, and \
               pin what you use to Favorites.",
        empty_text: None,
    },
    WalkthroughStop {
        id: "filters",
        targets: &[targets::FILTERS],
        sidebar: false,
        title: "Filters",
        text: "Toggle protocol, content type and status. Press ⌘F to search URLs, bodies or \
               SSE events.",
        empty_text: None,
    },
    WalkthroughStop {
        id: "table",
        targets: &[targets::TABLE],
        sidebar: false,
        title: "Requests",
        text: "Click a row to inspect it. ⌘C copies it as cURL, and right-click has more: \
               replay, pin, breakpoint, Map Local.",
        empty_text: Some(
            "Requests appear here as they happen. Click one to inspect it; right-click for \
             replay, pin, breakpoint and more.",
        ),
    },
    WalkthroughStop {
        id: "inspector",
        targets: &[targets::INSPECTOR],
        sidebar: false,
        title: "Inspector",
        text: "Read-only headers, bodies, timing and live SSE events for the selected request. \
               Dock it to the right or below.",
        empty_text: None,
    },
    WalkthroughStop {
        id: "rules",
        targets: &[targets::RULES],
        sidebar: false,
        title: "Change traffic",
        text: "Breakpoints pause and edit a request, response or event. Scripts rewrite with \
               JavaScript. Tools has Map Local and network conditions. The agent (MCP) server \
               is in Settings.",
        empty_text: None,
    },
    WalkthroughStop {
        id: "more",
        targets: &[targets::MORE],
        sidebar: false,
        title: "Everything else",
        text: "Settings, this tour and the theme live here. ⌘K opens the command palette, and \
               ⌘/ lists every shortcut.",
        empty_text: None,
    },
];

/// Plain rectangle in window pixels (`Box`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left offset in window CSS pixels.
    pub left: f32,
    /// Top offset in window CSS pixels.
    pub top: f32,
    /// Width in window CSS pixels.
    pub width: f32,
    /// Height in window CSS pixels.
    pub height: f32,
}

impl Rect {
    /// Converts GPUI window bounds in pixels into a plain [`Rect`].
    #[must_use]
    pub fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        Self {
            left: zoom::logical(bounds.origin.x),
            top: zoom::logical(bounds.origin.y),
            width: zoom::logical(bounds.size.width),
            height: zoom::logical(bounds.size.height),
        }
    }
}

impl From<Bounds<Pixels>> for Rect {
    fn from(bounds: Bounds<Pixels>) -> Self {
        Self::from_bounds(bounds)
    }
}

/// Edge of the spotlighted target on which a walkthrough tip is placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TipSide {
    /// Below the target.
    Below,
    /// Above the target.
    Above,
    /// To the right of the target.
    Right,
    /// To the left of the target.
    Left,
}

fn rect_changed(a: Rect, b: Rect) -> bool {
    (a.left - b.left).abs() > 0.5
        || (a.top - b.top).abs() > 0.5
        || (a.width - b.width).abs() > 0.5
        || (a.height - b.height).abs() > 0.5
}

/// Bounds of every currently mounted walkthrough target.
#[derive(Debug, Default)]
pub struct WalkthroughTargets {
    seen: HashMap<String, Rect>,
    generation: u64,
    /// The walkthrough currently points at a sidebar stop (the sidebar should stay expanded).
    pub hold_sidebar: bool,
}

impl Global for WalkthroughTargets {}

impl WalkthroughTargets {
    /// Records the window bounds observed for `id`.
    ///
    /// Separate GPUI views repaint independently when their own state changes, so targets remain
    /// registered across frames until explicitly cleared with [`Self::unregister`].
    pub fn register(&mut self, id: &str, rect: Rect, _at: Instant) {
        let changed = self
            .seen
            .get(id)
            .is_none_or(|prev| rect_changed(*prev, rect));
        if changed {
            self.seen.insert(id.to_owned(), rect);
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Removes `id` when its owning view unmounts or hides it.
    pub fn unregister(&mut self, id: &str) {
        if self.seen.remove(id).is_some() {
            self.generation = self.generation.wrapping_add(1);
        }
    }

    /// Monotonic counter bumped whenever any target is added, moved, resized, or removed.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Mounted target with non-zero layout bounds.
    fn visible(&self, id: &str) -> Option<Rect> {
        self.seen
            .get(id)
            .copied()
            .filter(|r| r.width > 1.0 && r.height > 1.0)
    }

    /// Stops that currently have something to point at (`availableStops`).
    #[must_use]
    pub fn available_stops(&self) -> Vec<WalkthroughStop> {
        STOPS
            .iter()
            .copied()
            .filter(|s| s.targets.iter().any(|t| self.visible(t).is_some()))
            .collect()
    }

    /// Union of the stop's visible targets, inset inside the viewport.
    #[must_use]
    pub fn spot(&self, stop: &WalkthroughStop, viewport: (f32, f32)) -> Option<Rect> {
        let visible_rects: Vec<_> = stop
            .targets
            .iter()
            .filter_map(|t| self.visible(t))
            .collect();
        union_rect(&visible_rects, viewport, 4.0)
    }
}

/// Record a target's window bounds (call during prepaint/paint of the target).
pub fn register_walkthrough_target(id: &str, bounds: Bounds<Pixels>, cx: &mut App) {
    cx.default_global::<WalkthroughTargets>().register(
        id,
        Rect::from_bounds(bounds),
        Instant::now(),
    );
}

/// Clear a target when its owning view hides or unmounts it.
pub fn unregister_walkthrough_target(id: &str, cx: &mut App) {
    if cx.has_global::<WalkthroughTargets>() {
        cx.global_mut::<WalkthroughTargets>().unregister(id);
    }
}

/// Clear several targets at once when a container hides or collapses.
pub fn unregister_walkthrough_targets(ids: &[&str], cx: &mut App) {
    if cx.has_global::<WalkthroughTargets>() {
        let targets = cx.global_mut::<WalkthroughTargets>();
        for id in ids {
            targets.unregister(id);
        }
    }
}

/// An invisible absolute marker that registers its parent's bounds under `id`; add it as a child
/// of a relatively positioned control.
pub fn walkthrough_target(id: &'static str) -> impl IntoElement {
    canvas(
        move |bounds, _, cx| register_walkthrough_target(id, bounds, cx),
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Whether the walkthrough asks the sidebar to stay expanded.
#[must_use]
pub fn walkthrough_holds_sidebar(cx: &App) -> bool {
    cx.try_global::<WalkthroughTargets>()
        .is_some_and(|t| t.hold_sidebar)
}

/// Smallest rectangle covering `rects`, kept `inset` inside the viewport (`unionRect`).
#[must_use]
pub fn union_rect(rects: &[Rect], viewport: (f32, f32), inset: f32) -> Option<Rect> {
    if rects.is_empty() {
        return None;
    }
    let left = rects
        .iter()
        .map(|r| r.left)
        .fold(f32::INFINITY, f32::min)
        .max(inset);
    let top = rects
        .iter()
        .map(|r| r.top)
        .fold(f32::INFINITY, f32::min)
        .max(inset);
    let right = rects
        .iter()
        .map(|r| r.left + r.width)
        .fold(f32::NEG_INFINITY, f32::max)
        .min(viewport.0 - inset);
    let bottom = rects
        .iter()
        .map(|r| r.top + r.height)
        .fold(f32::NEG_INFINITY, f32::max)
        .min(viewport.1 - inset);
    Some(Rect {
        left,
        top,
        width: (right - left).max(0.0),
        height: (bottom - top).max(0.0),
    })
}

/// Tip placement (`placeTooltip`): first side with room (below, above, right, left), else the
/// roomiest; always clamped inside the viewport. Returns `(side, left, top)`.
#[must_use]
pub fn place_tooltip(target: Rect, tip: (f32, f32), viewport: (f32, f32)) -> (TipSide, f32, f32) {
    let (gap, margin) = (12.0, 10.0);
    let room = |side: TipSide| match side {
        TipSide::Below => viewport.1 - (target.top + target.height) - gap - margin,
        TipSide::Above => target.top - gap - margin,
        TipSide::Right => viewport.0 - (target.left + target.width) - gap - margin,
        TipSide::Left => target.left - gap - margin,
    };
    let need = |side: TipSide| {
        if matches!(side, TipSide::Below | TipSide::Above) {
            tip.1
        } else {
            tip.0
        }
    };
    let order = [
        TipSide::Below,
        TipSide::Above,
        TipSide::Right,
        TipSide::Left,
    ];
    let clamp = |v: f32, max: f32| v.min(max - margin).max(margin).round();
    let Some(side) = order.into_iter().find(|s| room(*s) >= need(*s)) else {
        // When no side fits outside the spotlight, place inside the target's bottom-right corner.
        let left = clamp(
            target.left + target.width - tip.0 - margin,
            viewport.0 - tip.0,
        );
        let top = clamp(
            target.top + target.height - tip.1 - margin,
            viewport.1 - tip.1,
        );
        return (TipSide::Below, left, top);
    };
    let center_x = target.left + target.width / 2.0 - tip.0 / 2.0;
    let center_y = target.top + target.height / 2.0 - tip.1 / 2.0;
    let (left, top) = match side {
        TipSide::Below => (center_x, target.top + target.height + gap),
        TipSide::Above => (center_x, target.top - gap - tip.1),
        TipSide::Right => (target.left + target.width + gap, center_y),
        TipSide::Left => (target.left - gap - tip.0, center_y),
    };
    (
        side,
        clamp(left, viewport.0 - tip.0),
        clamp(top, viewport.1 - tip.1),
    )
}

#[derive(Default)]
struct MeasureTimer(bool);
impl Global for MeasureTimer {}

fn end(cx: &mut App) {
    let was_holding = cx.default_global::<WalkthroughTargets>().hold_sidebar;
    cx.default_global::<WalkthroughTargets>().hold_sidebar = false;
    if was_holding {
        crate::store(cx).update(cx, |_, cx| cx.notify());
    }
    super::dismiss(cx);
}

impl OverlayHost {
    fn go_walkthrough(&mut self, delta: isize, count: usize, cx: &mut Context<Self>) {
        self.walkthrough_step = onboarding::step_to(self.walkthrough_step, delta, count);
        cx.notify();
    }

    pub(super) fn render_walkthrough(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let viewport = window.viewport_size();
        let vp = (
            zoom::logical(viewport.width),
            zoom::logical(viewport.height),
        );
        let (stops, targets_gen) = {
            let targets = cx.default_global::<WalkthroughTargets>();
            (targets.available_stops(), targets.generation())
        };
        if !cx.default_global::<MeasureTimer>().0 {
            cx.default_global::<MeasureTimer>().0 = true;
            let mut last_gen = targets_gen;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(MEASURE_EVERY).await;
                    let keep_going = this
                        .update(cx, |_, cx| {
                            if crate::store(cx).read(cx).overlay
                                != crate::state::ActiveOverlay::Walkthrough
                            {
                                cx.default_global::<MeasureTimer>().0 = false;
                                return false;
                            }
                            let current_gen =
                                cx.default_global::<WalkthroughTargets>().generation();
                            if current_gen != last_gen {
                                last_gen = current_gen;
                                cx.notify();
                            }
                            true
                        })
                        .unwrap_or(false);
                    if !keep_going {
                        break;
                    }
                }
            })
            .detach();
        }
        let count = stops.len();
        let index = self.walkthrough_step.min(count.saturating_sub(1));
        let stop = stops.get(index).copied();
        let spot = stop.and_then(|s| cx.global::<WalkthroughTargets>().spot(&s, vp));
        let next_hold_sidebar =
            self.rendering_closing_gen.is_none() && stop.is_some_and(|s| s.sidebar);
        let prev_hold_sidebar = cx.default_global::<WalkthroughTargets>().hold_sidebar;
        if next_hold_sidebar != prev_hold_sidebar {
            cx.default_global::<WalkthroughTargets>().hold_sidebar = next_hold_sidebar;
            cx.defer(|cx| {
                crate::store(cx).update(cx, |_, cx| cx.notify());
            });
        }
        let has_records = !crate::store(cx).read(cx).snapshot.records.is_empty();
        let last = count > 0 && index + 1 == count;

        let closing = self.rendering_closing_gen.is_some();
        let mut root = div()
            .absolute()
            .inset_0()
            .overflow_hidden()
            .key_context(crate::actions::contexts::TOUR)
            .when(!closing, |d| {
                d.track_focus(&self.focus)
                    .tab_stop(false)
                    .tab_group()
                    .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.modifiers.modified() {
                            return;
                        }
                        match event.keystroke.key.as_str() {
                            "right" => this.go_walkthrough(1, count, cx),
                            "left" => this.go_walkthrough(-1, count, cx),
                            "enter" | "return" => {
                                if last {
                                    end(cx);
                                } else {
                                    this.go_walkthrough(1, count, cx);
                                }
                            }
                            "escape" => end(cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
            });
        let (Some(stop), Some(spot)) = (stop, spot) else {
            // Nothing measured yet: keep the window inert until targets paint
            // (or Esc / click ends it).
            return root
                .child(self.backdrop(|_, _, cx| end(cx), cx))
                .into_any_element();
        };

        // Inflate the spotlight by 4px so the ring has breathing room around the control.
        let pad = 4.0;
        let spot_left = (spot.left - pad).max(4.0);
        let spot_top = (spot.top - pad).max(4.0);
        let spot_right = (spot.left + spot.width + pad).min(vp.0 - 4.0);
        let spot_bottom = (spot.top + spot.height + pad).min(vp.1 - 4.0);
        let spot = Rect {
            left: spot_left,
            top: spot_top,
            width: (spot_right - spot_left).max(0.0),
            height: (spot_bottom - spot_top).max(0.0),
        };

        // Single rounded hole dim layer using a wide spread shadow so corners match the ring.
        let dim = p.walkthrough_dim.to_hsla();
        let spread = vp.0.max(vp.1) * 2.0 + 100.0;
        root = root
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .when(!closing, |d| {
                        d.occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| end(cx))
                    })
                    .child(
                        div()
                            .absolute()
                            .left(px(spot.left))
                            .top(px(spot.top))
                            .w(px(spot.width))
                            .h(px(spot.height))
                            .rounded(px(radii::SPOTLIGHT))
                            .shadow(vec![BoxShadow {
                                color: dim,
                                offset: point(px(0.0), px(0.0)),
                                blur_radius: px(0.0),
                                spread_radius: px(spread),
                                inset: false,
                            }]),
                    ),
            )
            .child(crate::components::motion::pulse(
                div()
                    .absolute()
                    .left(px(spot.left))
                    .top(px(spot.top))
                    .w(px(spot.width))
                    .h(px(spot.height))
                    .rounded(px(radii::SPOTLIGHT))
                    // `.walk-spot`: a 1px accent ring.
                    .border_1()
                    .border_color(p.accent.to_hsla()),
                "walk-spot-pulse",
                Animation::new(Duration::from_millis(motion::SSE_PULSE_MS))
                    .with_easing(pulsating_between(0.45, 1.0)),
                0.8,
                |el, d| el.opacity(d),
            ));

        let tip_w = metrics::WALKTHROUGH_TIP_WIDTH.min(vp.0 - metrics::OVERLAY_VIEWPORT_GUTTER);
        let tip_h = self.walkthrough_tip_height.unwrap_or(TIP_HEIGHT_ESTIMATE);
        let (side, left, top) = place_tooltip(spot, (tip_w, tip_h), vp);
        let text = if has_records {
            stop.text
        } else {
            stop.empty_text.unwrap_or(stop.text)
        };
        let host_entity = cx.entity().downgrade();
        let tip = div()
            .absolute()
            .left(px(left))
            .when(side == TipSide::Above, |d| {
                d.bottom(px((vp.1 - (spot.top - 12.0)).max(10.0)))
            })
            .when(side != TipSide::Above, |d| d.top(px(top)))
            .w(px(tip_w))
            .flex()
            .flex_col()
            .gap(px(space::MD))
            // `.walk-tip`: `--raised`, 10px radius (optical: one step under the 12px dialog).
            .pt(px(space::XL))
            .px(px(space::XL))
            .pb(px(space::LG))
            .rounded(px(radii::DIALOG - 2.0))
            .border_1()
            .border_color(p.line_strong.to_hsla())
            .bg(p.raised.to_hsla())
            .shadow_lg()
            .when(!closing, |d| d.occlude())
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let measured = zoom::logical(bounds.size.height);
                        if measured > 1.0
                            && let Some(entity) = host_entity.upgrade()
                        {
                            entity.update(cx, |this, cx| {
                                if this
                                    .walkthrough_tip_height
                                    .is_none_or(|prev| (prev - measured).abs() > 1.0)
                                {
                                    this.walkthrough_tip_height = Some(measured);
                                    cx.notify();
                                }
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            )
            .child(
                div()
                    .text_size(px(typography::H2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(stop.title),
            )
            .child(
                div()
                    .text_size(px(typography::BASE))
                    .line_height(px(18.0))
                    .text_color(p.muted.to_hsla())
                    .child(text),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .pt(px(space::XS))
                    .child(
                        div()
                            .flex_1()
                            .child(ui::muted(format!("{} of {count}", index + 1), &p)),
                    )
                    .when(!last, |d| {
                        d.child(
                            Button::new("walk-skip")
                                .small()
                                .ghost()
                                .h(px(metrics::CONTROL_SM))
                                .label("End tour")
                                .cursor_pointer()
                                .on_click(|_, _, cx| end(cx)),
                        )
                    })
                    .when(index > 0, |d| {
                        d.child(
                            Button::new("walk-back")
                                .px(px(space::LG))
                                .label("Back")
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.go_walkthrough(-1, count, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("walk-next")
                            .px(px(space::LG))
                            .primary()
                            .label(if last { "Done" } else { "Next" })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if last {
                                    end(cx);
                                } else {
                                    this.go_walkthrough(1, count, cx);
                                }
                            })),
                    ),
            )
            .with_animation(
                SharedString::from(format!("walk-tip-{}-{}", stop.id, self.overlay_epoch)),
                Animation::new(Duration::from_millis(motion::CONTENT_SWAP_MS))
                    .with_easing(ease_out_quint()),
                move |el, d| {
                    el.opacity(d).when(side != TipSide::Above, |el| {
                        el.top(px(top + motion::MENU_SLIDE_PX * (1.0 - d)))
                    })
                },
            );
        let root = root.child(tip);
        if closing {
            root.into_any_element()
        } else {
            root.focus_trap(
                SharedString::from(format!("walkthrough-trap-{}", self.overlay_epoch)),
                &self.focus,
            )
            .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f32, top: f32, width: f32, height: f32) -> Rect {
        Rect {
            left,
            top,
            width,
            height,
        }
    }

    #[test]
    fn targets_persist_across_independent_view_paints_until_unregistered() {
        let t0 = Instant::now();
        let mut t = WalkthroughTargets::default();
        assert!(t.available_stops().is_empty());
        t.register(targets::INSPECTOR, rect(0.0, 0.0, 300.0, 300.0), t0);
        t.register(
            targets::CAPTURE,
            rect(10.0, 10.0, 80.0, 24.0),
            t0 + Duration::from_secs(5),
        );
        t.register(
            targets::TABLE,
            rect(0.0, 40.0, 600.0, 400.0),
            t0 + Duration::from_secs(5),
        );
        t.register(
            targets::RULES,
            rect(0.0, 0.0, 0.0, 0.0),
            t0 + Duration::from_secs(5),
        );
        let ids: Vec<_> = t.available_stops().iter().map(|s| s.id).collect();
        assert_eq!(
            ids,
            vec!["capture", "table", "inspector"],
            "independently painted views stay visible; zero-size rules skipped"
        );
        t.unregister(targets::INSPECTOR);
        let ids_after: Vec<_> = t.available_stops().iter().map(|s| s.id).collect();
        assert_eq!(ids_after, vec!["capture", "table"]);
    }

    #[test]
    fn walkthrough_steps_clamp() {
        assert_eq!(onboarding::step_to(0, -1, 9), 0);
        assert_eq!(onboarding::step_to(8, 1, 9), 8);
        assert_eq!(onboarding::step_to(2, 1, 9), 3);
    }

    #[test]
    fn union_and_placement_match_reference_geometry() {
        let u = union_rect(
            &[rect(0.0, 10.0, 50.0, 20.0), rect(40.0, 0.0, 100.0, 10.0)],
            (120.0, 100.0),
            4.0,
        )
        .unwrap();
        assert_eq!(u, rect(4.0, 4.0, 112.0, 26.0));
        assert!(union_rect(&[], (1.0, 1.0), 4.0).is_none());
        let (side, left, top) = place_tooltip(
            rect(100.0, 20.0, 100.0, 30.0),
            (312.0, 150.0),
            (1200.0, 800.0),
        );
        assert_eq!((side, top), (TipSide::Below, 62.0));
        assert_eq!(left, 10.0, "clamped to margin");
        let (side, ..) = place_tooltip(
            rect(0.0, 600.0, 400.0, 190.0),
            (312.0, 150.0),
            (1200.0, 800.0),
        );
        assert_eq!(side, TipSide::Above);
        let (side, ..) = place_tooltip(
            rect(0.0, 0.0, 300.0, 800.0),
            (312.0, 150.0),
            (1200.0, 800.0),
        );
        assert_eq!(side, TipSide::Right);
    }
}
