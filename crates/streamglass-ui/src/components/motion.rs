//! Reduced-motion-safe entrance and pulse animations.
//!
//! GPUI's `with_animation` already renders a single static (final) frame while
//! [`App::reduce_motion`](gpui_kit::App::reduce_motion) is set, so every helper here degrades to
//! the end state with no extra branching. Durations come from [`crate::theme::motion`].

use std::time::Duration;

use crate::zoom::px;
use gpui_kit::{
    Animation, AnimationElement, AnimationExt as _, Div, ElementId, IntoElement, Styled, div,
    ease_out_quint,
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

/// Repeating attention ring (`ob-toggle-pulse`): an absolutely positioned 2px ring that grows by
/// `grow` px per side while fading out. Place it inside a `relative()` parent.
#[must_use]
pub fn pulse_ring(color: Color, id: impl Into<ElementId>, grow: f32) -> AnimationElement<Div> {
    div()
        .absolute()
        .inset_0()
        .rounded_full()
        .border_2()
        .border_color(color.to_hsla())
        .with_animation(
            id,
            Animation::new(Duration::from_millis(motion::SSE_PULSE_MS)).repeat(),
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
