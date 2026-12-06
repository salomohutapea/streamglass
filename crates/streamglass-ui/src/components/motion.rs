//! Reduced-motion-safe entrance and pulse animations.
//!
//! GPUI's `with_animation` already renders a single static (final) frame while
//! [`App::reduce_motion`](gpui_kit::App::reduce_motion) is set, so every helper here degrades to
//! the end state with no extra branching. Durations come from [`crate::theme::motion`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::zoom::px;
use gpui_kit::{
    Animation, AnimationElement, AnimationExt as _, AnyElement, Context, ElementId, IntoElement,
    Styled, Window, div, ease_out_quint,
};

use crate::theme::{Color, motion};

fn entrance(ms: u64) -> Animation {
    Animation::new(Duration::from_millis(ms)).with_easing(ease_out_quint())
}

/// Opacity 0 → 1 over `ms` milliseconds.
#[must_use]
pub fn fade_in<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<ElementId>,
    ms: u64,
) -> AnimationElement<E> {
    element.with_animation(id, entrance(ms), |el, d| el.opacity(d))
}

/// Opacity 0 → 1 while sliding up `distance` px (the element starts lower).
#[must_use]
pub fn fade_slide_up<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<ElementId>,
    distance: f32,
    ms: u64,
) -> AnimationElement<E> {
    element.with_animation(id, entrance(ms), move |el, d| {
        el.opacity(d).mt(px(distance * (1.0 - d)))
    })
}

/// Opacity 0 → 1 while sliding down `distance` px (the element starts higher).
#[must_use]
pub fn fade_slide_down<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<ElementId>,
    distance: f32,
    ms: u64,
) -> AnimationElement<E> {
    element.with_animation(id, entrance(ms), move |el, d| {
        el.opacity(d).mt(px(-distance * (1.0 - d)))
    })
}

/// Opacity 0 → 1 while sliding right `distance` px (the element starts further left).
#[must_use]
pub fn fade_slide_right<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<ElementId>,
    distance: f32,
    ms: u64,
) -> AnimationElement<E> {
    element.with_animation(id, entrance(ms), move |el, d| {
        el.opacity(d).ml(px(-distance * (1.0 - d)))
    })
}

/// Opacity 1 → 0 over `ms` milliseconds. GPUI cannot animate an unmounted element, so keep the
/// element mounted for `ms` after the close was requested (key `id` by a close generation) and
/// drop it afterwards. Under reduced motion it renders its final (hidden) frame at once.
#[must_use]
pub fn fade_out<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<ElementId>,
    ms: u64,
) -> AnimationElement<E> {
    element.with_animation(id, entrance(ms), |el, d| el.opacity(1.0 - d))
}

/// [`fade_slide_up`] delayed by `index` stagger steps ([`motion::STAGGER_MS`] each, capped at
/// [`motion::STAGGER_MAX_ITEMS`]) so list rows cascade in instead of popping together.
#[must_use]
pub fn stagger_fade_slide_up<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<ElementId>,
    distance: f32,
    ms: u64,
    index: usize,
) -> AnimationElement<E> {
    let delay = index.min(motion::STAGGER_MAX_ITEMS) as u64 * motion::STAGGER_MS;
    let total = (ms + delay).max(1) as f32;
    let (delay_f, ms_f) = (delay as f32, ms.max(1) as f32);
    let ease = ease_out_quint();
    element.with_animation(
        id,
        Animation::new(Duration::from_millis(ms + delay))
            .with_easing(move |t| ease(((t * total - delay_f) / ms_f).clamp(0.0, 1.0))),
        move |el, d| el.opacity(d).mt(px(distance * (1.0 - d))),
    )
}

/// Repeating attention ring (`ob-toggle-pulse`): an absolutely positioned 2px ring that grows by
/// `grow` px per side while fading out. Place it inside a `relative()` parent. It holds still
/// while the app is in the background (see [`pulse`]).
#[must_use]
pub fn pulse_ring(color: Color, id: impl Into<ElementId>, grow: f32) -> AnyElement {
    pulse(
        div()
            .absolute()
            .inset_0()
            .rounded_full()
            .border_2()
            .border_color(color.to_hsla()),
        id,
        Animation::new(Duration::from_millis(motion::SSE_PULSE_MS)),
        0.0,
        move |el, d| {
            let g = px(grow * d);
            el.opacity(0.65 * (1.0 - d))
                .top(-g)
                .left(-g)
                .right(-g)
                .bottom(-g)
        },
    )
}

// ---------------------------------------------------------------------------
// Perpetual-animation gating
// ---------------------------------------------------------------------------
//
// A repeating `with_animation` asks GPUI for a frame on every display refresh, and GPUI re-renders
// and repaints the whole view tree for each frame. That made a freshly launched window idle at
// ~20% CPU. Perpetual pulses therefore run only while the app is the foreground app, at a capped
// frame rate; in the background (or when the platform reports reduced motion) they render their
// static `rest` frame, which schedules no frames at all.

/// Frame-rate cap for perpetual pulses. They are slow, low-contrast opacity fades, so a handful
/// of steps per second reads as smooth while keeping the repaint cost a fraction of 60 fps.
pub const PULSE_MAX_FPS: f32 = 10.0;

/// Whether the app is the foreground app (some Streamglass window is key). Starts `true` so a
/// window that opens focused animates from its first frame.
static APP_ACTIVE: AtomicBool = AtomicBool::new(true);

/// Pure gating rule: a perpetual animation may request frames only while the app is active, the
/// element is on screen, and the user has not asked for reduced motion.
#[must_use]
pub const fn pulse_should_run(app_active: bool, visible: bool, reduce_motion: bool) -> bool {
    app_active && visible && !reduce_motion
}

/// Whether perpetual pulses may animate right now (app active; callers render pulses only for
/// elements that are mounted, i.e. visible). `reduce_motion` is enforced by GPUI itself inside
/// `with_animation`.
#[must_use]
pub fn pulses_enabled() -> bool {
    pulse_should_run(APP_ACTIVE.load(Ordering::Relaxed), true, false)
}

/// Record the app's foreground state. Returns `true` when it changed.
pub fn set_app_active(active: bool) -> bool {
    APP_ACTIVE.swap(active, Ordering::Relaxed) != active
}

/// Keep [`pulses_enabled`] in step with window focus. Call once from each window's root view
/// constructor; when the app moves between foreground and background every window re-renders once
/// so its pulses start or stop. The app counts as inactive only when no window is key.
pub fn track_window_activity<V: 'static>(window: &mut Window, cx: &mut Context<V>) {
    set_app_active(window.is_window_active() || cx.active_window().is_some());
    cx.observe_window_activation(window, |_, window, cx| {
        let changed = if window.is_window_active() {
            set_app_active(true)
        } else if cx.active_window().is_none() {
            set_app_active(false)
        } else {
            false
        };
        if changed {
            cx.refresh_windows();
        }
    })
    .detach();
}

/// Apply `animator` to `element` as a perpetual pulse driven by `animation` (forced to repeat and
/// capped at [`PULSE_MAX_FPS`]). While pulses are disabled the element renders once at the static
/// `rest` value (already eased, i.e. the value `animator` would receive) and requests no frames.
#[must_use]
pub fn pulse<E: IntoElement + Styled + 'static>(
    element: E,
    id: impl Into<ElementId>,
    animation: Animation,
    rest: f32,
    animator: impl Fn(E, f32) -> E + 'static,
) -> AnyElement {
    pulse_if(pulses_enabled(), element, id, animation, rest, animator)
}

/// [`pulse`] with the gate decided by the caller.
#[must_use]
pub fn pulse_if<E: IntoElement + Styled + 'static>(
    enabled: bool,
    element: E,
    id: impl Into<ElementId>,
    animation: Animation,
    rest: f32,
    animator: impl Fn(E, f32) -> E + 'static,
) -> AnyElement {
    if enabled {
        element
            .with_animation(id, animation.repeat().with_max_fps(PULSE_MAX_FPS), animator)
            .into_any_element()
    } else {
        animator(element, rest).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_runs_only_when_active_visible_and_motion_allowed() {
        assert!(pulse_should_run(true, true, false));
        assert!(!pulse_should_run(false, true, false), "background app");
        assert!(!pulse_should_run(true, false, false), "off-screen element");
        assert!(!pulse_should_run(true, true, true), "reduced motion");
        assert!(!pulse_should_run(false, false, true));
    }

    #[test]
    fn app_active_flag_reports_changes_only() {
        let before = APP_ACTIVE.load(Ordering::Relaxed);
        set_app_active(true);
        assert!(!set_app_active(true), "unchanged value is not a change");
        assert!(set_app_active(false));
        assert!(!pulses_enabled());
        assert!(set_app_active(true));
        assert!(pulses_enabled());
        set_app_active(before);
    }
}
