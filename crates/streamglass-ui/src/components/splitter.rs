//! Reusable vertical and horizontal splitters.
//!
//! - [`SplitterAxis`], [`clamp_size`], [`dragged_size`] and [`SplitterState`] are pure math (unit
//!   tested): clamping to `[min, max]`, converting pointer travel into a new size, keyboard
//!   steps and double-click reset to the default.
//! - [`Splitter`] builds the 5px handle element: idle `--line`, light accent on hover and keyboard
//!   focus, stronger accent while pressed/dragging, `col-resize` / `row-resize` cursor, optional focus handle + key context so arrow
//!   keys can resize it, and an optional double-click reset.

use crate::zoom::{self, px};
use gpui_kit::base::InteractiveElementExt as _;
use gpui_kit::{
    App, AppContext as _, Context, Div, ElementId, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, MouseButton, ParentElement as _, Pixels, Point, Render, Role, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Window, div,
};

use super::primitives::{TooltipText as _, focus_ring_shadow};
use crate::theme::{Color, StreamglassPalette, metrics};

/// Which way the handle resizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitterAxis {
    /// A vertical bar between side-by-side panes; dragging changes *widths* (x axis).
    Vertical,
    /// A horizontal bar between stacked panes; dragging changes *heights* (y axis).
    Horizontal,
}

impl SplitterAxis {
    /// The pointer coordinate this axis tracks.
    #[must_use]
    pub fn coord(self, pointer: Point<Pixels>) -> f32 {
        match self {
            // Pointer positions are screen pixels; sizes are design pixels.
            Self::Vertical => zoom::logical(pointer.x),
            Self::Horizontal => zoom::logical(pointer.y),
        }
    }

    /// Default handle thickness.
    #[must_use]
    pub fn default_thickness(self) -> f32 {
        match self {
            Self::Vertical => metrics::SIDEBAR_SPLITTER,
            Self::Horizontal => metrics::INSPECTOR_BELOW_SPLITTER,
        }
    }
}

/// Clamp `value` to `[min, max]`; a degenerate range (`max < min`) pins to `min`.
#[must_use]
pub fn clamp_size(value: f32, min: f32, max: f32) -> f32 {
    value.min(max.max(min)).max(min)
}

/// New pane size after the pointer moved from `start_pointer` to `pointer` while the pane had
/// `start_size`. `invert` is for panes anchored to the far edge (a right-hand inspector grows
/// when the pointer moves left).
#[must_use]
pub fn dragged_size(
    start_size: f32,
    start_pointer: f32,
    pointer: f32,
    invert: bool,
    min: f32,
    max: f32,
) -> f32 {
    let travel = pointer - start_pointer;
    clamp_size(start_size + if invert { -travel } else { travel }, min, max)
}

/// Size model of one splitter: current size, bounds, default and the active drag origin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitterState {
    pub axis: SplitterAxis,
    pub size: f32,
    pub min: f32,
    pub max: f32,
    pub default_size: f32,
    /// Pane anchored to the far edge (grows as the pointer moves toward the start).
    pub invert: bool,
    drag: Option<(f32, f32)>,
}

impl SplitterState {
    /// Creates a splitter state clamped to `[min, max]`.
    #[must_use]
    pub fn new(axis: SplitterAxis, default_size: f32, min: f32, max: f32) -> Self {
        Self {
            axis,
            size: clamp_size(default_size, min, max),
            min,
            max,
            default_size: clamp_size(default_size, min, max),
            invert: false,
            drag: None,
        }
    }

    /// Marks the pane as anchored to the far edge.
    #[must_use]
    pub fn inverted(mut self) -> Self {
        self.invert = true;
        self
    }

    /// Returns `true` while a drag gesture is in progress.
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// Start a drag at the pointer position.
    pub fn begin(&mut self, pointer: Point<Pixels>) {
        self.drag = Some((self.size, self.axis.coord(pointer)));
    }

    /// Follow the pointer; returns the new (clamped) size, or `None` when no drag is active.
    pub fn update(&mut self, pointer: Point<Pixels>) -> Option<f32> {
        let (start_size, start_pointer) = self.drag?;
        self.size = dragged_size(
            start_size,
            start_pointer,
            self.axis.coord(pointer),
            self.invert,
            self.min,
            self.max,
        );
        Some(self.size)
    }

    /// Finish the drag; returns the final size to persist, if a drag was active.
    pub fn end(&mut self) -> Option<f32> {
        self.drag.take().map(|_| self.size)
    }

    /// Double-click: back to the default size.
    pub fn reset(&mut self) -> f32 {
        self.drag = None;
        self.size = self.default_size;
        self.size
    }

    /// Keyboard resize by `delta` px (positive grows the pane).
    pub fn nudge(&mut self, delta: f32) -> f32 {
        self.size = clamp_size(self.size + delta, self.min, self.max);
        self.size
    }
}

/// Invisible drag ghost: the handle moves nothing visually, the pane resizes live instead.
struct SplitterGhost;

impl Render for SplitterGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

type ResetHandler = Box<dyn Fn(&mut Window, &mut App)>;

/// Builder for the splitter handle element.
pub struct Splitter {
    id: ElementId,
    axis: SplitterAxis,
    thickness: f32,
    dragging: bool,
    hairline: bool,
    keyboard_focused: bool,
    tooltip: Option<SharedString>,
    focus: Option<FocusHandle>,
    key_context: Option<&'static str>,
    on_reset: Option<ResetHandler>,
}

impl Splitter {
    /// Creates a splitter handle builder along `axis`.
    #[must_use]
    pub fn new(id: impl Into<ElementId>, axis: SplitterAxis) -> Self {
        Self {
            id: id.into(),
            axis,
            thickness: axis.default_thickness(),
            dragging: false,
            hairline: false,
            keyboard_focused: false,
            tooltip: None,
            focus: None,
            key_context: None,
            on_reset: None,
        }
    }

    /// Overrides the handle thickness in pixels.
    #[must_use]
    pub fn thickness(mut self, thickness: f32) -> Self {
        self.thickness = thickness;
        self
    }

    /// Render a centered 1px hairline inside an expanded hit box (at least 8px wide/tall),
    /// thickening to 2px accent on hover, press, drag, or keyboard focus.
    #[must_use]
    pub fn hairline(mut self) -> Self {
        self.hairline = true;
        self
    }

    /// Paint the accent highlight while a drag is in flight.
    #[must_use]
    pub fn dragging(mut self, dragging: bool) -> Self {
        self.dragging = dragging;
        self
    }

    /// Paint the focused hairline/wash when the handle holds keyboard focus.
    #[must_use]
    pub fn keyboard_focused(mut self, focused: bool) -> Self {
        self.keyboard_focused = focused;
        self
    }

    /// Attach a tooltip to the splitter handle.
    #[must_use]
    pub fn tooltip_text(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    /// Keyboard-focusable handle (arrow keys are bound on `key_context`).
    #[must_use]
    pub fn focus_handle(mut self, handle: &FocusHandle) -> Self {
        self.focus = Some(handle.clone());
        self
    }

    /// Sets the GPUI key context for keyboard resizing.
    #[must_use]
    pub fn key_context(mut self, context: &'static str) -> Self {
        self.key_context = Some(context);
        self
    }

    /// Double-click resets the pane to its default size.
    #[must_use]
    pub fn on_reset(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_reset = Some(Box::new(handler));
        self
    }

    /// The handle element. `payload` is the drag value the view's `on_drag_move::<Payload>`
    /// receives.
    #[must_use]
    pub fn render<Payload: 'static>(
        self,
        payload: Payload,
        palette: &StreamglassPalette,
    ) -> Stateful<Div> {
        let vertical = self.axis == SplitterAxis::Vertical;
        let palette_copy = *palette;
        let hover = palette.splitter_hover().to_hsla();
        // Pressed / dragging reads stronger than hover so the grab is acknowledged immediately.
        let pressed = palette.splitter_active().to_hsla();
        let focus_bg = palette.splitter_hover().to_hsla();
        let group_name: SharedString = format!("splitter-group-{}", self.id).into();
        let active = self.dragging || self.keyboard_focused;
        let thickness = if self.hairline {
            self.thickness.max(metrics::COLUMN_RESIZER_WIDTH)
        } else {
            self.thickness
        };
        let mut handle = div().id(self.id.clone()).role(Role::Splitter).flex_none();
        if self.hairline {
            let accent = palette.accent.to_hsla();
            let focus_wash = palette.accent.opacity(0.12).to_hsla();
            let idle_line = if active {
                accent
            } else {
                palette.line.to_hsla()
            };
            let line_id = (self.id, "hairline");
            let line_el = if vertical {
                div()
                    .id(line_id)
                    .w(px(if active { 2.0 } else { 1.0 }))
                    .h_full()
                    .bg(idle_line)
                    .group_hover(group_name.clone(), move |s| s.w(px(2.0)).bg(accent))
            } else {
                div()
                    .id(line_id)
                    .h(px(if active { 2.0 } else { 1.0 }))
                    .w_full()
                    .bg(idle_line)
                    .group_hover(group_name.clone(), move |s| s.h(px(2.0)).bg(accent))
            };
            handle = handle
                .group(group_name)
                .flex()
                .items_center()
                .justify_center()
                .bg(if active {
                    focus_wash
                } else {
                    Color::TRANSPARENT.to_hsla()
                })
                .child(line_el)
                .hover(move |style| style.bg(focus_wash))
                .active(move |style| style.bg(pressed.opacity(0.28)))
                .focus_visible(move |style| {
                    style
                        .bg(focus_wash)
                        .shadow(focus_ring_shadow(&palette_copy))
                });
        } else {
            let idle = if active {
                palette.splitter_active()
            } else {
                palette.line
            }
            .to_hsla();
            handle = handle
                .bg(idle)
                .hover(move |style| style.bg(hover))
                .active(move |style| style.bg(pressed))
                // Keyboard focus (arrow keys resize) must be visible, not only on hover.
                .focus_visible(move |style| {
                    style.bg(focus_bg).shadow(focus_ring_shadow(&palette_copy))
                });
        }
        handle = if vertical {
            handle.w(px(thickness)).h_full().cursor_col_resize()
        } else {
            handle.h(px(thickness)).w_full().cursor_row_resize()
        };
        if let Some(tooltip) = self.tooltip {
            handle = handle.tooltip_text(tooltip);
        }
        if let Some(context) = self.key_context {
            handle = handle.key_context(context);
        }
        if let Some(focus) = self.focus {
            let focus = focus.tab_stop(true);
            let on_press = focus.clone();
            handle = handle
                .track_focus(&focus)
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    on_press.focus(window, cx)
                });
        }
        if let Some(reset) = self.on_reset {
            handle = handle.on_double_click(move |_, window, cx| reset(window, cx));
        }
        handle.on_drag(payload, |_, _, _, cx: &mut App| -> Entity<SplitterGhost> {
            cx.new(|_| SplitterGhost)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(x: f32, y: f32) -> Point<Pixels> {
        Point { x: px(x), y: px(y) }
    }

    #[test]
    fn clamp_pins_to_bounds_and_survives_a_degenerate_range() {
        assert_eq!(clamp_size(100.0, 180.0, 420.0), 180.0);
        assert_eq!(clamp_size(500.0, 180.0, 420.0), 420.0);
        assert_eq!(clamp_size(300.0, 180.0, 420.0), 300.0);
        // A window too small for the pane: min wins, never a panic or a negative range.
        assert_eq!(clamp_size(300.0, 180.0, 100.0), 180.0);
    }

    #[test]
    fn axis_tracks_the_matching_pointer_coordinate() {
        assert_eq!(SplitterAxis::Vertical.coord(pt(10.0, 99.0)), 10.0);
        assert_eq!(SplitterAxis::Horizontal.coord(pt(10.0, 99.0)), 99.0);
        assert_eq!(
            SplitterAxis::Vertical.default_thickness(),
            metrics::SIDEBAR_SPLITTER
        );
        assert_eq!(
            SplitterAxis::Horizontal.default_thickness(),
            metrics::INSPECTOR_BELOW_SPLITTER
        );
    }

    #[test]
    fn dragging_translates_pointer_travel_into_a_clamped_size() {
        assert_eq!(
            dragged_size(216.0, 216.0, 266.0, false, 180.0, 420.0),
            266.0
        );
        assert_eq!(
            dragged_size(216.0, 216.0, 100.0, false, 180.0, 420.0),
            180.0
        );
        assert_eq!(
            dragged_size(216.0, 216.0, 900.0, false, 180.0, 420.0),
            420.0
        );
        // Far-edge pane: moving the pointer left grows it.
        assert_eq!(dragged_size(300.0, 700.0, 650.0, true, 200.0, 600.0), 350.0);
        assert_eq!(dragged_size(300.0, 700.0, 800.0, true, 200.0, 600.0), 200.0);
    }

    #[test]
    fn state_drags_from_the_press_point_and_commits_on_end() {
        let mut state = SplitterState::new(SplitterAxis::Vertical, 216.0, 180.0, 420.0);
        assert_eq!(
            state.update(pt(300.0, 0.0)),
            None,
            "no drag without a press"
        );
        state.begin(pt(216.0, 40.0));
        assert!(state.is_dragging());
        assert_eq!(
            state.update(pt(246.0, 400.0)),
            Some(246.0),
            "y is ignored on a vertical bar"
        );
        assert_eq!(state.update(pt(1000.0, 0.0)), Some(420.0));
        assert_eq!(state.end(), Some(420.0));
        assert!(!state.is_dragging());
        assert_eq!(state.end(), None);
    }

    #[test]
    fn horizontal_state_and_inverted_panes_follow_their_axis() {
        let mut below =
            SplitterState::new(SplitterAxis::Horizontal, 300.0, 120.0, 600.0).inverted();
        below.begin(pt(5.0, 500.0));
        assert_eq!(below.update(pt(900.0, 450.0)), Some(350.0));
        assert_eq!(below.update(pt(0.0, 800.0)), Some(120.0));
    }

    #[test]
    fn double_click_resets_and_cancels_a_drag() {
        let mut state = SplitterState::new(SplitterAxis::Vertical, 216.0, 180.0, 420.0);
        state.begin(pt(216.0, 0.0));
        state.update(pt(400.0, 0.0));
        assert_eq!(state.reset(), 216.0);
        assert!(!state.is_dragging());
        assert_eq!(state.size, 216.0);
        assert_eq!(state.update(pt(300.0, 0.0)), None);
    }

    #[test]
    fn keyboard_nudges_clamp() {
        let mut state = SplitterState::new(SplitterAxis::Vertical, 216.0, 180.0, 420.0);
        assert_eq!(state.nudge(-100.0), 180.0);
        assert_eq!(state.nudge(10.0), 190.0);
        assert_eq!(state.nudge(1000.0), 420.0);
    }

    #[test]
    fn the_default_size_is_clamped_into_range() {
        let state = SplitterState::new(SplitterAxis::Vertical, 10.0, 180.0, 420.0);
        assert_eq!((state.size, state.default_size), (180.0, 180.0));
    }
}
