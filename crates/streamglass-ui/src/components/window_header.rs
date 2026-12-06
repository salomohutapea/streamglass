//! Full-header window drag and double-click zoom for every Streamglass window.
//!
//! # Why this exists
//!
//! Streamglass windows use a hidden-inset titlebar, so the app draws its own header and must
//! move the window itself (`WindowOptions::app_owns_titlebar_drag = true`, see
//! [`crate::window_options`]). Three bugs came from the first implementation:
//!
//! 1. Only the 52px main `Toolbar` handled drags. The 46px headers of the utility windows,
//!    editors, About and the detached inspector had no drag or double-click handling at all.
//! 2. `Window::start_window_move` fires from an `on_mouse_move` listener, and GPUI only calls an
//!    element's mouse-move listener while the pointer is *inside* it. Pressing on the toolbar's
//!    empty strip below the `streamglass | IP | Recording` capsule and dragging straight down left
//!    the 52px toolbar before the first move event, so the window never moved.
//! 3. Interactive controls inside the header must not start a drag.
//!
//! # How it works
//!
//! - [`window_drag_bar`] / [`window_header_frame`] / [`aux_window_header`] mark the *entire*
//!   header with `WindowControlArea::Drag` + `titlebar_double_click` and arm a per-window
//!   [`WindowDragState`] on left mouse-down (unless a control already called
//!   [`prevent_window_drag`], which Buttons do implicitly).
//! - [`window_drag_root`] hooks the same state on the window's root container, whose bounds cover
//!   the whole window. Dragging down out of the header keeps delivering move events to the
//!   root, so the window moves from *any* non-interactive header pixel.
//! - The state lives in a [`WindowDragRegistry`] global keyed by window id, so stateless helper
//!   functions such as `ui::window_header(title, palette)` need no view field.
//!
//! The decision logic ([`WindowDragState::arm`], [`WindowDragState::decide_move`]) is pure and
//! unit-tested; the `Window`-taking methods only adapt GPUI types.

use std::collections::HashMap;

use crate::zoom::{fixed_px, px};
use gpui_kit::base::{GlobalState, InteractiveElementExt as _, TextSelection};
use gpui_kit::{
    App, Div, ElementId, FontWeight, Global, InteractiveElement, IntoElement, MouseButton,
    MouseMoveEvent, ParentElement as _, SharedString, Stateful, Styled as _, Window,
    WindowControlArea, WindowId, div,
};

use crate::theme::{StreamglassPalette, metrics, space, typography};

/// What a mouse-move means for an armed (or idle) drag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragDecision {
    /// Not armed: ignore the move.
    Idle,
    /// Armed, but the left button is no longer down: the press ended elsewhere; disarm.
    Released,
    /// Armed and the left button is down while moving: hand the drag to the OS.
    StartMove,
}

/// "A press started on a header and has not yet turned into a window move."
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WindowDragState {
    armed: bool,
}

impl WindowDragState {
    /// Whether a header press is waiting to become a window move.
    #[must_use]
    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Pure arming rule: a press arms the drag unless a control already claimed it.
    pub fn arm(&mut self, default_prevented: bool) {
        self.armed = !default_prevented;
    }

    /// Arm from a header `mouse_down` listener. Buttons and other controls call
    /// `Window::prevent_default` first (children run before parents), which leaves the drag unarmed.
    pub fn arm_from_header(&mut self, window: &Window) {
        self.arm(window.default_prevented());
    }

    /// Pure move rule; always disarms once it returns anything but [`DragDecision::Idle`].
    pub fn decide_move(&mut self, pressed_button: Option<MouseButton>) -> DragDecision {
        if !self.armed {
            return DragDecision::Idle;
        }
        self.armed = false;
        if pressed_button == Some(MouseButton::Left) {
            DragDecision::StartMove
        } else {
            DragDecision::Released
        }
    }

    /// Handle a `mouse_move`; returns `true` when the OS window move was started. The pointer
    /// press must not also drag-select text or start an in-app drag.
    pub fn handle_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if self.decide_move(event.pressed_button) != DragDecision::StartMove {
            return false;
        }
        GlobalState::suppress_text_selection(cx);
        TextSelection::end(window, cx);
        cx.stop_active_drag(window);
        window.start_window_move();
        true
    }

    /// Forget a pending press (`mouse_up`).
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

/// Per-window [`WindowDragState`], so header helpers that own no view state can still drag.
#[derive(Default)]
pub struct WindowDragRegistry {
    states: HashMap<WindowId, WindowDragState>,
}

impl Global for WindowDragRegistry {}

impl WindowDragRegistry {
    /// Run `f` on this window's state; the entry is dropped again once it is disarmed.
    fn with_state<R>(
        window: &Window,
        cx: &mut App,
        f: impl FnOnce(&mut WindowDragState, &mut App) -> R,
    ) -> R {
        let id = window.window_handle().window_id();
        let mut state = cx
            .default_global::<Self>()
            .states
            .remove(&id)
            .unwrap_or_default();
        let result = f(&mut state, cx);
        if state.is_armed() {
            cx.default_global::<Self>().states.insert(id, state);
        }
        result
    }

    /// Header `mouse_down`.
    pub fn press(window: &Window, cx: &mut App) {
        Self::with_state(window, cx, |state, cx| {
            state.arm_from_header(window);
            if state.is_armed() {
                // The header moves the window; it never starts a text selection.
                GlobalState::suppress_text_selection(cx);
            }
        });
    }

    /// Header or root `mouse_move`.
    pub fn moved(event: &MouseMoveEvent, window: &mut Window, cx: &mut App) {
        // Hot path (every mouse move): bail out cheaply unless a header press is pending.
        let id = window.window_handle().window_id();
        if !cx
            .try_global::<Self>()
            .is_some_and(|registry| registry.states.contains_key(&id))
        {
            return;
        }
        let Some(mut state) = cx.default_global::<Self>().states.remove(&id) else {
            return;
        };
        state.handle_move(event, window, cx);
        if state.is_armed() {
            cx.default_global::<Self>().states.insert(id, state);
        }
    }

    /// `mouse_up` (or release outside the window).
    pub fn release(window: &Window, cx: &mut App) {
        cx.default_global::<Self>()
            .states
            .remove(&window.window_handle().window_id());
    }
}

/// Opt an interactive control out of window dragging without blocking its own clicks
/// (`prevent_default` only stops *parents* from treating the press as a header press).
#[must_use]
pub fn prevent_window_drag<E: InteractiveElement>(element: E) -> E {
    element.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
}

/// Mark a `Stateful<Div>` inside a header as draggable and double-click-zoomable via
/// [`WindowDragRegistry`]. Interactive children inside it can still call [`prevent_window_drag`].
#[must_use]
pub fn allow_window_drag(element: Stateful<Div>) -> Stateful<Div> {
    element
        .window_control_area(WindowControlArea::Drag)
        .on_double_click(|_, window, _| window.titlebar_double_click())
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            WindowDragRegistry::press(window, cx)
        })
        .on_mouse_up(MouseButton::Left, |_, window, cx| {
            WindowDragRegistry::release(window, cx)
        })
        .on_mouse_move(|event, window, cx| WindowDragRegistry::moved(event, window, cx))
}

/// A header-height drag region: `WindowControlArea::Drag`, double-click zoom and the press →
/// move arming. Style it further (flex, padding, background) as needed.
#[must_use]
pub fn window_drag_bar(id: impl Into<ElementId>, height: f32) -> Stateful<Div> {
    allow_window_drag(
        div()
            .id(id)
            // Header strips hold the macOS traffic lights, which do not zoom.
            .h(fixed_px(height))
            .w_full()
            .flex_none(),
    )
}

/// Hook the window's root container so a press that starts in a header keeps moving the window
/// after the pointer leaves the header (for example straight down from the empty toolbar strip).
/// Call this on the outermost element of every window's content.
#[must_use]
pub fn window_drag_root<E: InteractiveElement>(element: E) -> E {
    element
        .on_mouse_move(|event, window, cx| WindowDragRegistry::moved(event, window, cx))
        .on_mouse_up(MouseButton::Left, |_, window, cx| {
            WindowDragRegistry::release(window, cx)
        })
        .on_mouse_up_out(MouseButton::Left, |_, window, cx| {
            WindowDragRegistry::release(window, cx)
        })
}

/// A themed header strip: [`window_drag_bar`] + flex row, traffic-light inset, panel fill and a
/// bottom border. `height` is `metrics::TOOLBAR_HEIGHT` (52) for the main toolbar and
/// `metrics::WINDOW_HEADER_HEIGHT` (46) everywhere else.
#[must_use]
pub fn window_header_frame(
    id: impl Into<ElementId>,
    height: f32,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    window_drag_bar(id, height)
        .flex()
        .items_center()
        .pl(fixed_px(metrics::TITLEBAR_INSET_LEFT))
        .border_b_1()
        .border_color(palette.line.to_hsla())
        .bg(palette.panel.to_hsla())
}

/// The title text of an aux window header (14px/600).
fn header_title(title: impl Into<SharedString>) -> Div {
    div()
        // A long document name must ellipsize instead of pushing the right slot out of view.
        .min_w_0()
        .truncate()
        .text_size(px(typography::WINDOW_HEADER_TITLE))
        .font_weight(FontWeight::SEMIBOLD)
        .child(title.into())
}

/// `.window-header`: 46px draggable strip with the traffic-light inset and a 14px/600 title.
/// Used by Settings, Tools, Connect a device, About, the editors and the detached inspector.
#[must_use]
pub fn aux_window_header(
    title: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    window_header_frame("window-header", metrics::WINDOW_HEADER_HEIGHT, palette)
        .gap(px(space::MD))
        .pr(px(space::XL))
        .child(header_title(title))
}

/// [`aux_window_header`] with a muted right-aligned slot (editor headers: summary, status).
#[must_use]
pub fn aux_window_header_with_right(
    title: impl Into<SharedString>,
    right: impl IntoElement,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    window_header_frame("window-header", metrics::WINDOW_HEADER_HEIGHT, palette)
        .justify_between()
        .gap(px(space::LG))
        .pr(px(space::XL))
        .child(header_title(title))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(space::MD))
                .text_color(palette.muted.to_hsla())
                .child(right),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_press_arms_the_drag() {
        let mut state = WindowDragState::default();
        assert!(!state.is_armed());
        state.arm(false);
        assert!(state.is_armed());
    }

    #[test]
    fn a_control_that_prevented_default_leaves_the_drag_unarmed() {
        let mut state = WindowDragState::default();
        state.arm(true);
        assert!(!state.is_armed());
        assert_eq!(
            state.decide_move(Some(MouseButton::Left)),
            DragDecision::Idle
        );

        // A later plain press re-arms; a later control press clears a stale arm.
        state.arm(false);
        assert!(state.is_armed());
        state.arm(true);
        assert!(!state.is_armed());
    }

    #[test]
    fn moving_with_the_left_button_down_starts_exactly_one_window_move() {
        let mut state = WindowDragState::default();
        state.arm(false);
        assert_eq!(
            state.decide_move(Some(MouseButton::Left)),
            DragDecision::StartMove
        );
        // Disarmed immediately: the OS swallows the mouse-up, so no second move may start.
        assert!(!state.is_armed());
        assert_eq!(
            state.decide_move(Some(MouseButton::Left)),
            DragDecision::Idle
        );
    }

    #[test]
    fn moving_without_the_button_down_disarms_without_moving() {
        for pressed in [None, Some(MouseButton::Right), Some(MouseButton::Middle)] {
            let mut state = WindowDragState::default();
            state.arm(false);
            assert_eq!(state.decide_move(pressed), DragDecision::Released);
            assert!(!state.is_armed());
        }
    }

    #[test]
    fn idle_state_ignores_every_move() {
        let mut state = WindowDragState::default();
        assert_eq!(
            state.decide_move(Some(MouseButton::Left)),
            DragDecision::Idle
        );
        assert_eq!(state.decide_move(None), DragDecision::Idle);
    }

    #[test]
    fn mouse_up_disarms() {
        let mut state = WindowDragState::default();
        state.arm(false);
        state.disarm();
        assert!(!state.is_armed());
        assert_eq!(
            state.decide_move(Some(MouseButton::Left)),
            DragDecision::Idle
        );
    }
}
