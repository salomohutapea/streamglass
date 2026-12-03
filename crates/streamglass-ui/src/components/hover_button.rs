//! Oscillation-proof expand-on-hover icon buttons.
//!
//! Toolbar/inspector icon buttons reveal a text label on hover (200ms expand-in) and collapse it
//! again on leave (160ms expand-out). The label changes the button's width, which shifts its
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

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, Context, Div, ElementId, FontWeight,
    InteractiveElement as _, IntoElement as _, ParentElement as _, Pixels, Point, SharedString,
    Stateful, Styled as _, div, ease_out_quint,
};

use super::primitives::icon;
use super::window_header::prevent_window_drag;
use crate::theme::{Color, StreamglassPalette, metrics};

/// Label expand-in duration.
pub const EXPAND_IN_MS: u64 = 200;
/// Label expand-out (collapse) duration; a collapsing entry older than this is finished.
pub const EXPAND_OUT_MS: u64 = 160;
/// Delay after which [`schedule_collapse_cleanup`] prunes finished collapse nodes.
pub const COLLAPSE_CLEANUP_MS: u64 = 170;
/// How long after a switch a spurious reflow `hover = true` bounce is still suppressed.
pub const SETTLE_WINDOW_MS: u64 = 280;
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
}

fn distance(a: Point<Pixels>, b: Point<Pixels>) -> f32 {
    let dx = f32::from(a.x) - f32::from(b.x);
    let dy = f32::from(a.y) - f32::from(b.y);
    dx.hypot(dy)
}

impl HoverExpandTracker {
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
            if self.is_reflow_bounce(id, cursor_pos, now) {
                return if pruned {
                    HoverUpdate::Changed
                } else {
                    HoverUpdate::IgnoredReflow
                };
            }
            self.seq = self.seq.wrapping_add(1);
            if let Some(previous) = self.hovered.take() {
                self.start_collapse(previous, now);
                self.last_left = Some(previous);
            }
            self.collapsing.retain(|entry| entry.id != id);
            self.hovered = Some(id);
            self.hovered_anim = self.seq;
        } else if self.hovered == Some(id) {
            self.seq = self.seq.wrapping_add(1);
            self.hovered = None;
            self.start_collapse(id, now);
            self.last_left = Some(id);
        } else {
            return Self::update(pruned);
        }

        self.last_switch_at = Some(now);
        self.last_switch_pos = cursor_pos;
        HoverUpdate::Changed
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
        let max_w = (text.chars().count() as f32 * 7.5 + 12.0).clamp(44.0, 120.0);
        let label = || {
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(font_size))
                .font_weight(weight)
                .child(SharedString::from(text))
        };
        if self.hovered == Some(id) {
            return Some(
                label()
                    .with_animation(
                        ElementId::NamedInteger("expand-in".into(), self.hovered_anim),
                        Animation::new(Duration::from_millis(EXPAND_IN_MS))
                            .with_easing(ease_out_quint()),
                        move |el, d| el.max_w(px(max_w * d)).ml(px(gap * d)).opacity(d),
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
                        .with_easing(ease_out_quint()),
                    move |el, d| {
                        let r = (1.0 - d.max(started)).max(0.0);
                        el.max_w(px(max_w * r)).ml(px(gap * r)).opacity(r)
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
    let button = div()
        .id(id)
        .relative()
        .h(px(metrics::TOOL_BUTTON_HEIGHT))
        .min_w(px(metrics::TOOL_BUTTON_MIN_WIDTH))
        .px(px(7.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .text_color(color.to_hsla());
    let button = if active {
        button.bg(palette.selection.to_hsla())
    } else if hovered && !disabled {
        button.bg(palette.hover.to_hsla())
    } else {
        button
    };
    let button = if disabled {
        button
    } else {
        button.cursor_pointer()
    };
    prevent_window_drag(button).child(icon(glyph, metrics::ICON, color))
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
        for step in [16, 32, 64, 120, 280] {
            // The first call after the collapse finished also prunes it, which asks for one
            // refresh (`Changed`); the bounce itself must still never take the hover.
            let outcome = tracker.set_hovered_at("scripts", true, at(141.0, 20.5), ms(t1, step));
            let expected = if step == 280 {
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
