//! Oscillation-proof expand-on-hover icon buttons.
//!
//! Toolbar/inspector icon buttons reveal a text label on hover and collapse it again on leave.
//! Views use the "calm" timing ([`HoverExpandTracker::calm`]): the label waits [`INTENT_MS`] so a
//! pointer sweeping across the toolbar does not set off every button, then expands over
//! [`EXPAND_IN_MS`] and collapses over [`EXPAND_OUT_MS`] with an ease-out-cubic curve. Once a
//! label is open (or was closed less than [`HANDOFF_MS`] ago), moving to a neighbour swaps
//! immediately. The label changes the button's width, which shifts its
//! neighbours *under a stationary cursor*:
//!
//! ```text
//! cursor stops on [Breakpoints]   ->  Breakpoints expands, Scripts collapses
//! layout reflows                  ->  Scripts now sits under the cursor: hover(Scripts) = true
//! Scripts expands, Breakpoints collapses  ->  reflow again  ->  hover(Breakpoints) = true ...
//! ```
//!
//! That ping-pong never settles. [`HoverExpandTracker::set_hovered_at`] breaks it with a
//! *stationary-cursor layout-shift guard*: for [`SETTLE_WINDOW_MS`] after a switch, a
//! `hover = true` for a button that is currently collapsing (or was just left) is ignored unless
//! the pointer has moved at least [`CURSOR_EPSILON_PX`] from where the switch happened. A real
//! pointer move always switches immediately.
//!
//! The decision logic takes explicit `Instant`s and cursor positions so it is deterministic and
//! unit-tested; [`HoverExpandTracker::set_hovered`] adapts it to the wall clock.

use std::time::{Duration, Instant};

use crate::zoom::{fixed_px, px};
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, Div, ElementId, FontWeight,
    InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels, Point, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, div,
};

use super::primitives::{focusable_button, icon};
use super::window_header::prevent_window_drag;
use crate::theme::{Color, StreamglassPalette, metrics, motion, space};

/// Label expand-in duration.
pub const EXPAND_IN_MS: u64 = motion::EXPAND_IN_MS;
/// Label expand-out (collapse) duration; a collapsing entry older than this is finished.
pub const EXPAND_OUT_MS: u64 = motion::EXPAND_OUT_MS;
/// Delay after which [`schedule_collapse_cleanup`] prunes finished collapse nodes.
pub const COLLAPSE_CLEANUP_MS: u64 = 150;
/// How long after a switch a spurious reflow `hover = true` bounce is still suppressed.
/// Covers the whole expand-in so the reflow it causes cannot bounce.
pub const SETTLE_WINDOW_MS: u64 = 260;
/// Hover-intent delay before the first label of a visit expands.
pub const INTENT_MS: u64 = motion::HOVER_INTENT_MS;
/// After a label closes, a hover within this window expands immediately (sibling handoff).
pub const HANDOFF_MS: u64 = 300;

/// Ease-out-cubic: softer than ease-out-quint, which lands most of the motion in the first ~60ms.
#[must_use]
pub fn ease_out_cubic(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}
/// Pointer travel (px) below which the cursor counts as "has not moved".
pub const CURSOR_EPSILON_PX: f32 = 4.0;

/// Outcome of a hover update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoverUpdate {
    /// State changed: the view must re-render.
    Changed,
    /// Nothing to do (already in that state, or a leave for a button that is not hovered).
    Unchanged,
    /// A layout-shift bounce under a stationary cursor was suppressed.
    IgnoredReflow,
    /// The hover is waiting out the intent delay; call [`HoverExpandTracker::promote_pending`]
    /// after [`INTENT_MS`] (see [`apply_hover`]).
    Pending,
}

impl HoverUpdate {
    /// Whether the view needs `cx.notify()`.
    #[must_use]
    pub fn changed(self) -> bool {
        self == Self::Changed
    }
}

/// A label that is animating out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CollapsingEntry {
    id: &'static str,
    /// Keys the expand-out animation so each collapse plays exactly once.
    anim_id: u64,
    started_at: Instant,
}

/// Coordinates smooth expand-on-hover and collapse-on-leave label animations for icon buttons.
#[derive(Debug, Default)]
pub struct HoverExpandTracker {
    hovered: Option<&'static str>,
    /// Keys the expand-in animation of the hovered button.
    hovered_anim: u64,
    collapsing: Vec<CollapsingEntry>,
    seq: u64,
    last_switch_at: Option<Instant>,
    last_switch_pos: Option<Point<Pixels>>,
    /// The button that lost hover in the last applied change (guards its reflow bounce).
    last_left: Option<&'static str>,
    /// Hover-intent delay for the first label of a visit (`None` = expand immediately).
    intent: Option<Duration>,
    /// A hover waiting out [`Self::intent`].
    pending: Option<&'static str>,
    /// Bumped whenever `pending` changes so a stale promotion timer is ignored.
    pending_gen: u64,
}

fn distance(a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    let dx = f32::from(a.x) - f32::from(b.x);
    let dy = f32::from(a.y) - f32::from(b.y);
    dx.hypot(dy)
}

impl HoverExpandTracker {
    /// The tracker views use: [`INTENT_MS`] hover intent plus sibling handoff.
    #[must_use]
    pub fn calm() -> Self {
        Self {
            intent: Some(Duration::from_millis(INTENT_MS)),
            ..Self::default()
        }
    }

    /// Generation of the current pending hover (pass to [`Self::promote_pending`]).
    #[must_use]
    pub fn pending_gen(&self) -> u64 {
        self.pending_gen
    }

    /// A label is open, or one closed less than [`HANDOFF_MS`] ago.
    fn is_awake(&self, now: Instant) -> bool {
        self.hovered.is_some()
            || self.last_switch_at.is_some_and(|at| {
                now.saturating_duration_since(at) <= Duration::from_millis(HANDOFF_MS)
            })
    }

    /// Expand the pending hover once its intent delay has elapsed. `gen` must match
    /// [`Self::pending_gen`] from when the timer started, so a hover that already left is ignored.
    pub fn promote_pending(&mut self, generation: u64, now: Instant) -> HoverUpdate {
        if generation != self.pending_gen {
            return HoverUpdate::Unchanged;
        }
        let Some(id) = self.pending.take() else {
            return HoverUpdate::Unchanged;
        };
        self.prune(now);
        self.hover_now(id, None, now);
        HoverUpdate::Changed
    }

    /// Wall-clock adapter for [`Self::set_hovered_at`]; returns `true` when the view must refresh.
    pub fn set_hovered(
        &mut self,
        id: &'static str,
        hovered: bool,
        cursor_pos: Option<Point<Pixels>>,
    ) -> bool {
        self.set_hovered_at(id, hovered, cursor_pos, Instant::now())
            .changed()
    }

    /// Apply a hover change for `id` at `now` with the pointer at `cursor_pos` (if known).
    pub fn set_hovered_at(
        &mut self,
        id: &'static str,
        hovered: bool,
        cursor_pos: Option<Point<Pixels>>,
        now: Instant,
    ) -> HoverUpdate {
        let pruned = self.prune(now);

        if hovered {
            if self.hovered == Some(id) {
                return Self::update(pruned);
            }
            if self.intent.is_some() && !self.is_awake(now) {
                if self.pending == Some(id) {
                    return Self::update(pruned);
                }
                self.pending = Some(id);
                self.pending_gen = self.pending_gen.wrapping_add(1);
                return HoverUpdate::Pending;
            }
            if self.is_reflow_bounce(id, cursor_pos, now) {
                return if pruned {
                    HoverUpdate::Changed
                } else {
                    HoverUpdate::IgnoredReflow
                };
            }
            self.hover_now(id, cursor_pos, now);
            HoverUpdate::Changed
        } else if self.hovered == Some(id) {
            self.seq = self.seq.wrapping_add(1);
            self.hovered = None;
            self.start_collapse(id, now);
            self.last_left = Some(id);
            self.last_switch_at = Some(now);
            self.last_switch_pos = cursor_pos;
            HoverUpdate::Changed
        } else {
            if self.pending == Some(id) {
                self.pending = None;
                self.pending_gen = self.pending_gen.wrapping_add(1);
            }
            Self::update(pruned)
        }
    }

    /// Make `id` the expanded button now, collapsing the previous one.
    fn hover_now(&mut self, id: &'static str, cursor_pos: Option<Point<Pixels>>, now: Instant) {
        if self.pending.is_some() {
            self.pending = None;
            self.pending_gen = self.pending_gen.wrapping_add(1);
        }
        self.seq = self.seq.wrapping_add(1);
        if let Some(previous) = self.hovered.take() {
            self.start_collapse(previous, now);
            self.last_left = Some(previous);
        }
        self.collapsing.retain(|entry| entry.id != id);
        self.hovered = Some(id);
        self.hovered_anim = self.seq;
        self.last_switch_at = Some(now);
        self.last_switch_pos = cursor_pos;
    }

    fn update(pruned: bool) -> HoverUpdate {
        if pruned {
            HoverUpdate::Changed
        } else {
            HoverUpdate::Unchanged
        }
    }

    fn start_collapse(&mut self, id: &'static str, now: Instant) {
        self.collapsing.retain(|entry| entry.id != id);
        self.collapsing.push(CollapsingEntry {
            id,
            anim_id: self.seq,
            started_at: now,
        });
    }

    /// `true` when `hover = true` for `id` is a reflow artefact: shortly after a switch, for a
    /// button that is collapsing / was just left, with the pointer not moved.
    fn is_reflow_bounce(
        &self,
        id: &'static str,
        cursor_pos: Option<Point<Pixels>>,
        now: Instant,
    ) -> bool {
        let (Some(at), Some(last_pos), Some(pos)) =
            (self.last_switch_at, self.last_switch_pos, cursor_pos)
        else {
            return false;
        };
        let settling = now.saturating_duration_since(at) <= Duration::from_millis(SETTLE_WINDOW_MS);
        let was_left =
            self.last_left == Some(id) || self.collapsing.iter().any(|entry| entry.id == id);
        settling && was_left && distance(pos, last_pos) < CURSOR_EPSILON_PX
    }

    /// Drop collapse nodes whose animation has finished; `true` if any were removed.
    pub fn prune(&mut self, now: Instant) -> bool {
        let before = self.collapsing.len();
        self.collapsing.retain(|entry| {
            now.saturating_duration_since(entry.started_at) < Duration::from_millis(EXPAND_OUT_MS)
        });
        self.collapsing.len() != before
    }

    /// Whether `id` is the hovered (expanded) button.
    #[must_use]
    pub fn is_hovered(&self, id: &'static str) -> bool {
        self.hovered == Some(id)
    }

    /// Whether `id`'s label is still animating out.
    #[must_use]
    pub fn is_collapsing(&self, id: &'static str) -> bool {
        self.collapsing.iter().any(|entry| entry.id == id)
    }

    /// Number of collapse nodes still tracked (cleanup bookkeeping).
    #[must_use]
    pub fn collapsing_count(&self) -> usize {
        self.collapsing.len()
    }

    /// The animated label for `id`: expanding while hovered, collapsing right after leave,
    /// otherwise `None`. Both animations are skipped under reduced motion by GPUI.
    #[must_use]
    pub fn render_label(
        &self,
        id: &'static str,
        text: &'static str,
        gap: f32,
        font_size: f32,
        weight: FontWeight,
    ) -> Option<AnyElement> {
        self.render_label_inner(id, text, gap, font_size, weight, false)
    }

    /// Fixed-pixel variant of [`Self::render_label`] for controls inside the unzoomed 52px titlebar.
    #[must_use]
    pub fn render_label_fixed(
        &self,
        id: &'static str,
        text: &'static str,
        gap: f32,
        font_size: f32,
        weight: FontWeight,
    ) -> Option<AnyElement> {
        self.render_label_inner(id, text, gap, font_size, weight, true)
    }

    fn render_label_inner(
        &self,
        id: &'static str,
        text: &'static str,
        gap: f32,
        font_size: f32,
        weight: FontWeight,
        fixed: bool,
    ) -> Option<AnyElement> {
        let size = move |v: f32| if fixed { fixed_px(v) } else { px(v) };
        let max_w = (text.chars().count() as f32 * 6.5 + 12.0).clamp(36.0, 112.0);
        let label = || {
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(size(font_size))
                .font_weight(weight)
                .child(SharedString::from(text))
        };
        if self.hovered == Some(id) {
            return Some(
                label()
                    .with_animation(
                        ElementId::NamedInteger("expand-in".into(), self.hovered_anim),
                        Animation::new(Duration::from_millis(EXPAND_IN_MS))
                            .with_easing(ease_out_cubic),
                        move |el, d| el.max_w(size(max_w * d)).ml(size(gap * d)).opacity(d),
                    )
                    .into_any_element(),
            );
        }
        let entry = self.collapsing.iter().find(|entry| entry.id == id)?;
        let remaining = Duration::from_millis(EXPAND_OUT_MS)
            .checked_sub(Instant::now().saturating_duration_since(entry.started_at))?;
        // Resume a collapse already underway instead of replaying it from full width.
        let started =
            1.0 - remaining.as_secs_f32() / Duration::from_millis(EXPAND_OUT_MS).as_secs_f32();
        Some(
            label()
                .with_animation(
                    ElementId::NamedInteger("expand-out".into(), entry.anim_id),
                    Animation::new(Duration::from_millis(EXPAND_OUT_MS))
                        .with_easing(ease_out_cubic),
                    move |el, d| {
                        let r = (1.0 - d.max(started)).max(0.0);
                        el.max_w(size(max_w * r)).ml(size(gap * r)).opacity(r)
                    },
                )
                .into_any_element(),
        )
    }
}

/// Re-render once the collapse animations have finished and drop their nodes, so a finished
/// collapse never lingers (and never holds a stale animation id). Call after every hover change
/// that leaves entries collapsing.
pub fn schedule_collapse_cleanup<V: 'static>(
    cx: &mut Context<V>,
    tracker: impl Fn(&mut V) -> &mut HoverExpandTracker + 'static,
) {
    cx.spawn(async move |this, cx| {
        cx.background_executor()
            .timer(Duration::from_millis(COLLAPSE_CLEANUP_MS))
            .await;
        let _ = this.update(cx, |view, cx| {
            if tracker(view).prune(Instant::now()) {
                cx.notify();
            }
        });
    })
    .detach();
}

/// Route a hover change for `id` through `tracker` and do the follow-up work: re-render on a
/// change, schedule collapse cleanup, and, when the hover is waiting out the intent delay,
/// promote it after [`INTENT_MS`] unless the pointer has left by then.
pub fn apply_hover<V: 'static>(
    view: &mut V,
    cx: &mut Context<V>,
    tracker: fn(&mut V) -> &mut HoverExpandTracker,
    id: &'static str,
    hovered: bool,
    cursor_pos: Option<Point<Pixels>>,
) {
    match tracker(view).set_hovered_at(id, hovered, cursor_pos, Instant::now()) {
        HoverUpdate::Changed => after_change(view, cx, tracker),
        HoverUpdate::Pending => {
            let generation = tracker(view).pending_gen();
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(INTENT_MS))
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if tracker(view)
                        .promote_pending(generation, Instant::now())
                        .changed()
                    {
                        after_change(view, cx, tracker);
                    }
                });
            })
            .detach();
        }
        HoverUpdate::Unchanged | HoverUpdate::IgnoredReflow => {}
    }
}

fn after_change<V: 'static>(
    view: &mut V,
    cx: &mut Context<V>,
    tracker: fn(&mut V) -> &mut HoverExpandTracker,
) {
    cx.notify();
    if tracker(view).collapsing_count() > 0 {
        schedule_collapse_cleanup(cx, tracker);
    }
}

/// Shared look of a 28px pill icon button whose label expands on hover (`tool-button`).
///
/// Callers add `.on_hover(…)` (forwarding to [`HoverExpandTracker::set_hovered`] with
/// `window.mouse_position()`), `.on_click(…)`, an optional tooltip, and finally
/// `.children(tracker.render_label(…))`. The button opts out of window dragging.
#[must_use]
pub fn expand_icon_button(
    id: impl Into<ElementId>,
    glyph: IconName,
    color: Color,
    active: bool,
    hovered: bool,
    disabled: bool,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    build_expand_icon_button(
        id,
        glyph,
        color,
        active,
        hovered,
        disabled,
        palette.hover,
        palette.selection,
        palette.selection,
        None,
        false,
        palette,
    )
}

/// Variant of [`expand_icon_button`] for buttons hosted inside a macOS Liquid Glass capsule.
/// Keeps the idle fill transparent so the underlying `NSGlassEffectView` shows through, and uses
/// translucent hover/active pills on the foreground surface.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn expand_icon_button_glass(
    id: impl Into<ElementId>,
    glyph: IconName,
    color: Color,
    active: bool,
    hovered: bool,
    disabled: bool,
    dark: bool,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let hover_bg = palette.text.opacity(if dark { 0.09 } else { 0.07 });
    let active_bg = palette.accent.opacity(if dark { 0.22 } else { 0.18 });
    build_expand_icon_button(
        id, glyph, color, active, hovered, disabled, hover_bg, active_bg, active_bg, None, false,
        palette,
    )
}

/// Fixed-pixel variant of [`expand_icon_button`] for the unzoomed 52px main-window titlebar.
/// Anchors any status dot to the icon box so label expansion never slides the dot over text.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn expand_icon_button_fixed(
    id: impl Into<ElementId>,
    glyph: IconName,
    color: Color,
    active: bool,
    hovered: bool,
    disabled: bool,
    dot: Option<Color>,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let press_bg = palette.selection.opacity(0.6);
    build_expand_icon_button(
        id,
        glyph,
        color,
        active,
        hovered,
        disabled,
        palette.hover,
        palette.selection,
        press_bg,
        dot.map(|c| (c, Some(palette.raised))),
        true,
        palette,
    )
}

/// Glass, fixed-pixel variant of [`expand_icon_button`] for the unzoomed 52px main-window titlebar.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn expand_icon_button_glass_fixed(
    id: impl Into<ElementId>,
    glyph: IconName,
    color: Color,
    active: bool,
    hovered: bool,
    disabled: bool,
    dark: bool,
    dot: Option<Color>,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let hover_bg = palette.text.opacity(if dark { 0.09 } else { 0.07 });
    let active_bg = palette.accent.opacity(if dark { 0.22 } else { 0.18 });
    let press_bg = palette.text.opacity(if dark { 0.16 } else { 0.13 });
    build_expand_icon_button(
        id,
        glyph,
        color,
        active,
        hovered,
        disabled,
        hover_bg,
        active_bg,
        press_bg,
        dot.map(|c| (c, None)),
        true,
        palette,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_expand_icon_button(
    id: impl Into<ElementId>,
    glyph: IconName,
    color: Color,
    active: bool,
    hovered: bool,
    disabled: bool,
    hover_bg: Color,
    active_bg: Color,
    press_bg: Color,
    dot: Option<(Color, Option<Color>)>,
    fixed: bool,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let size = |v: f32| if fixed { fixed_px(v) } else { px(v) };
    let palette_copy = *palette;
    let button = div()
        .id(id)
        .relative()
        .h(size(metrics::TOOL_BUTTON_HEIGHT))
        .min_w(size(metrics::TOOL_BUTTON_MIN_WIDTH))
        // Optical: (30px min width - 16px icon) / 2, tied to the fixed control size.
        .px(size(7.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .text_color(color.to_hsla());
    let button = if active {
        button.bg(active_bg.to_hsla())
    } else if hovered && !disabled {
        button.bg(hover_bg.to_hsla())
    } else {
        button
    };
    let button = if disabled {
        button
    } else {
        // Immediate hover fill (the intent delay governs label expansion only), pressed feedback,
        // and a keyboard-only focus ring (no ring on mouse click).
        let button = if active {
            button
        } else {
            button.hover(move |style| style.bg(hover_bg.to_hsla()))
        };
        focusable_button(
            button
                .cursor_pointer()
                .active(move |style| style.bg(press_bg.to_hsla())),
            &palette_copy,
        )
    };
    let glyph_el = if fixed {
        Icon::new(glyph)
            .size(fixed_px(metrics::ICON))
            .text_color(color.to_hsla())
    } else {
        icon(glyph, metrics::ICON, color)
    };
    let icon_box = div()
        .relative()
        .flex_none()
        .size(size(metrics::ICON))
        .flex()
        .items_center()
        .justify_center()
        .child(glyph_el)
        .when_some(dot, |el, (dot_color, cutout)| {
            let dot_size = if cutout.is_some() {
                space::SM + 2.0
            } else {
                space::SM
            };
            el.child(
                div()
                    .absolute()
                    .top(size(-2.0))
                    .right(size(-2.0))
                    .size(size(dot_size))
                    .rounded_full()
                    .when_some(cutout, |d, ring| d.border_1().border_color(ring.to_hsla()))
                    .bg(dot_color.to_hsla()),
            )
        });
    prevent_window_drag(button).child(icon_box)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, y: f32) -> Option<Point<Pixels>> {
        Some(Point { x: px(x), y: px(y) })
    }

    fn ms(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    #[test]
    fn calm_first_hover_waits_for_intent_then_expands() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::calm();
        assert_eq!(
            tracker.set_hovered_at("tools", true, at(10.0, 10.0), t0),
            HoverUpdate::Pending
        );
        assert!(!tracker.is_hovered("tools"));
        let generation = tracker.pending_gen();
        assert_eq!(
            tracker.promote_pending(generation, ms(t0, INTENT_MS)),
            HoverUpdate::Changed
        );
        assert!(tracker.is_hovered("tools"));
    }

    #[test]
    fn calm_sweep_that_leaves_before_intent_expands_nothing() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::calm();
        tracker.set_hovered_at("breakpoints", true, at(10.0, 10.0), t0);
        let stale = tracker.pending_gen();
        tracker.set_hovered_at("breakpoints", false, at(40.0, 10.0), ms(t0, 40));
        assert_eq!(
            tracker.promote_pending(stale, ms(t0, INTENT_MS)),
            HoverUpdate::Unchanged
        );
        assert!(!tracker.is_hovered("breakpoints"));
    }

    #[test]
    fn calm_neighbour_hands_off_immediately_while_awake() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::calm();
        tracker.set_hovered_at("scripts", true, at(10.0, 10.0), t0);
        let generation = tracker.pending_gen();
        tracker.promote_pending(generation, ms(t0, INTENT_MS));
        let t1 = ms(t0, 400);
        tracker.set_hovered_at("scripts", false, at(50.0, 10.0), t1);
        assert_eq!(
            tracker.set_hovered_at("tools", true, at(50.0, 10.0), ms(t1, 10)),
            HoverUpdate::Changed
        );
        assert!(tracker.is_hovered("tools"));
    }

    #[test]
    fn calm_waits_again_after_the_handoff_window() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::calm();
        tracker.set_hovered_at("scripts", true, at(10.0, 10.0), t0);
        let generation = tracker.pending_gen();
        tracker.promote_pending(generation, ms(t0, INTENT_MS));
        let t1 = ms(t0, 400);
        tracker.set_hovered_at("scripts", false, at(300.0, 10.0), t1);
        assert_eq!(
            tracker.set_hovered_at("tools", true, at(60.0, 10.0), ms(t1, HANDOFF_MS + 50)),
            HoverUpdate::Pending
        );
    }

    #[test]
    fn moving_from_scripts_to_breakpoints_transitions_cleanly() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();

        assert_eq!(
            tracker.set_hovered_at("scripts", true, at(100.0, 20.0), t0),
            HoverUpdate::Changed
        );
        assert!(tracker.is_hovered("scripts"));
        assert_eq!(tracker.collapsing_count(), 0);

        // The pointer travels 40px to Breakpoints: Scripts' leave then Breakpoints' enter.
        let t1 = ms(t0, 120);
        assert_eq!(
            tracker.set_hovered_at("scripts", false, at(140.0, 20.0), t1),
            HoverUpdate::Changed
        );
        assert_eq!(
            tracker.set_hovered_at("breakpoints", true, at(140.0, 20.0), t1),
            HoverUpdate::Changed
        );

        assert!(tracker.is_hovered("breakpoints"));
        assert!(!tracker.is_hovered("scripts"));
        assert!(tracker.is_collapsing("scripts"));
        assert!(!tracker.is_collapsing("breakpoints"));
    }

    #[test]
    fn switching_directly_between_buttons_collapses_the_previous_one() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();
        tracker.set_hovered_at("scripts", true, at(100.0, 20.0), t0);
        // Enter for the next button arrives before the previous leave.
        assert!(
            tracker
                .set_hovered_at("breakpoints", true, at(140.0, 20.0), ms(t0, 100))
                .changed()
        );
        assert!(tracker.is_hovered("breakpoints"));
        assert!(tracker.is_collapsing("scripts"));
        // The late leave for Scripts is a no-op, not a state flip.
        assert_eq!(
            tracker.set_hovered_at("scripts", false, at(140.0, 20.0), ms(t0, 101)),
            HoverUpdate::Unchanged
        );
        assert!(tracker.is_hovered("breakpoints"));
    }

    #[test]
    fn reflow_bounce_at_the_same_cursor_position_is_ignored() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();
        tracker.set_hovered_at("scripts", true, at(100.0, 20.0), t0);
        let t1 = ms(t0, 120);
        tracker.set_hovered_at("breakpoints", true, at(140.0, 20.0), t1);
        assert!(tracker.is_collapsing("scripts"));

        // Scripts collapsing slides it back under the stationary cursor: it reports hover=true
        // over and over while the layout settles. None of it may flip the state back.
        for step in [16, 32, 64, 120, 250] {
            // The first call after the collapse finished also prunes it, which asks for one
            // refresh (`Changed`); the bounce itself must still never take the hover.
            let outcome = tracker.set_hovered_at("scripts", true, at(141.0, 20.5), ms(t1, step));
            let expected = if step == 250 {
                HoverUpdate::Changed
            } else {
                HoverUpdate::IgnoredReflow
            };
            assert_eq!(outcome, expected, "bounce at +{step}ms");
            assert!(tracker.is_hovered("breakpoints"));
        }
        // Breakpoints reflowing out from under the cursor and back is bounded too: its leave is
        // honoured (so it can never get stuck expanded) and its bounce is then suppressed.
        let t2 = ms(t1, 290);
        assert!(
            tracker
                .set_hovered_at("breakpoints", false, at(140.0, 20.0), t2)
                .changed()
        );
        assert_eq!(
            tracker.set_hovered_at("breakpoints", true, at(140.0, 20.0), ms(t2, 16)),
            HoverUpdate::IgnoredReflow
        );
        assert_eq!(tracker.hovered, None);
    }

    #[test]
    fn the_guard_does_not_apply_without_a_cursor_position_or_after_the_settle_window() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();
        tracker.set_hovered_at("scripts", true, at(100.0, 20.0), t0);
        tracker.set_hovered_at("breakpoints", true, at(140.0, 20.0), ms(t0, 100));

        // Unknown pointer: cannot prove it is stationary, so the switch is honoured.
        assert!(
            tracker
                .set_hovered_at("scripts", true, None, ms(t0, 110))
                .changed()
        );
        assert!(tracker.is_hovered("scripts"));

        tracker.set_hovered_at("breakpoints", true, at(140.0, 20.0), ms(t0, 120));
        // Long after the switch the same pointer position is a real re-enter.
        let late = ms(t0, 120 + SETTLE_WINDOW_MS + 1);
        assert!(
            tracker
                .set_hovered_at("scripts", true, at(140.0, 20.0), late)
                .changed()
        );
        assert!(tracker.is_hovered("scripts"));
    }

    #[test]
    fn moving_the_cursor_back_switches_immediately() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();
        tracker.set_hovered_at("scripts", true, at(100.0, 20.0), t0);
        let t1 = ms(t0, 120);
        tracker.set_hovered_at("breakpoints", true, at(140.0, 20.0), t1);

        // 5px of real movement beats the guard even though Scripts is still collapsing.
        let outcome = tracker.set_hovered_at("scripts", true, at(135.0, 20.0), ms(t1, 20));
        assert_eq!(outcome, HoverUpdate::Changed);
        assert!(tracker.is_hovered("scripts"));
        assert!(!tracker.is_hovered("breakpoints"));
        assert!(tracker.is_collapsing("breakpoints"));
        // Scripts is expanding again, so it is no longer a collapse node.
        assert!(!tracker.is_collapsing("scripts"));

        // Exactly at the epsilon counts as moved.
        let mut exact = HoverExpandTracker::default();
        exact.set_hovered_at("a", true, at(0.0, 0.0), t0);
        exact.set_hovered_at("b", true, at(50.0, 0.0), ms(t0, 10));
        assert!(
            exact
                .set_hovered_at("a", true, at(50.0 - CURSOR_EPSILON_PX, 0.0), ms(t0, 20))
                .changed()
        );
    }

    #[test]
    fn prune_clears_finished_collapses_after_the_cleanup_delay() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();
        tracker.set_hovered_at("scripts", true, at(100.0, 20.0), t0);
        tracker.set_hovered_at("scripts", false, at(100.0, 20.0), ms(t0, 50));
        assert_eq!(tracker.collapsing_count(), 1);

        // Still animating just before it ends…
        assert!(!tracker.prune(ms(t0, 50 + EXPAND_OUT_MS - 1)));
        assert_eq!(tracker.collapsing_count(), 1);
        // …and gone once the scheduled cleanup (170ms) runs.
        assert!(tracker.prune(ms(t0, 50 + COLLAPSE_CLEANUP_MS)));
        assert_eq!(tracker.collapsing_count(), 0);
        assert!(!tracker.is_collapsing("scripts"));
        assert!(!tracker.prune(ms(t0, 1000)));
    }

    #[test]
    fn set_hovered_at_prunes_expired_entries_itself() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();
        tracker.set_hovered_at("a", true, at(0.0, 0.0), t0);
        tracker.set_hovered_at("a", false, at(0.0, 0.0), ms(t0, 10));
        // An unrelated leave long after still reports the pruning so the view refreshes.
        let outcome = tracker.set_hovered_at("b", false, at(300.0, 0.0), ms(t0, 400));
        assert_eq!(outcome, HoverUpdate::Changed);
        assert_eq!(tracker.collapsing_count(), 0);
    }

    #[test]
    fn repeated_hover_and_stray_leave_are_noops() {
        let t0 = Instant::now();
        let mut tracker = HoverExpandTracker::default();
        assert_eq!(
            tracker.set_hovered_at("a", false, at(0.0, 0.0), t0),
            HoverUpdate::Unchanged
        );
        assert_eq!(
            tracker.set_hovered_at("a", true, at(0.0, 0.0), t0),
            HoverUpdate::Changed
        );
        assert_eq!(
            tracker.set_hovered_at("a", true, at(0.0, 0.0), ms(t0, 5)),
            HoverUpdate::Unchanged
        );
        assert!(tracker.set_hovered("a", false, None));
        assert!(!tracker.is_hovered("a"));
    }

    #[test]
    fn render_label_follows_hover_and_collapse_state() {
        let mut tracker = HoverExpandTracker::default();
        assert!(
            tracker
                .render_label("a", "Export", 5.0, 11.0, FontWeight::MEDIUM)
                .is_none()
        );
        tracker.set_hovered("a", true, None);
        assert!(
            tracker
                .render_label("a", "Export", 5.0, 11.0, FontWeight::MEDIUM)
                .is_some()
        );
        tracker.set_hovered("a", false, None);
        assert!(
            tracker
                .render_label("a", "Export", 5.0, 11.0, FontWeight::MEDIUM)
                .is_some()
        );
        tracker.prune(Instant::now() + Duration::from_millis(EXPAND_OUT_MS + 1));
        assert!(
            tracker
                .render_label("a", "Export", 5.0, 11.0, FontWeight::MEDIUM)
                .is_none()
        );
    }
}
