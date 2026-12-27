//! Shared, reusable GPUI building blocks for every Streamglass window.
//!
//! The modules here own *behavior that must be identical everywhere*:
//!
//! - [`window_header`]: full-header window drag and double-click zoom (every 52px/46px header).
//! - [`hover_button`]: the oscillation-proof expand-on-hover icon button tracker.
//! - [`splitter`]: vertical/horizontal splitter math and the splitter handle element.
//! - [`dialog`]: safe window closing plus the dialog/window footer frames.
//! - [`primitives`]: tokens-based text, pill, badge, card, banner, … primitives.
//! - [`motion`]: reduced-motion-safe entrance and pulse animations.
//!
//! Windows must build on these instead of re-implementing them; `windows::ui` re-exports the
//! subset it used to own so existing callers keep compiling.

pub(crate) mod brand;
pub mod dialog;
pub mod dropdown;
pub mod editor_support;
pub mod glass;
pub mod hover_button;
pub mod motion;
pub mod primitives;
pub mod splitter;
pub mod window_header;

pub use dialog::{
    DialogFooter, DialogFrame, DialogHeader, WindowFooter, cancel_button, close_button,
    close_current_window, close_window, confirm_dialog_body, confirm_in_window, dialog_backdrop,
    done_button, primary_button, secondary_button,
};
pub use dropdown::{
    METHOD_ANY_LABEL, METHOD_ANY_VALUE, METHOD_CHOICES, MethodListDelegate, SelectOption,
    combo_input, menu_button, method_input, method_label, method_list_state, method_matches,
    method_value_from_label, select_field, select_state, text_field,
};
pub use glass::{
    GlassLayer, GlassRadius, GlassSpec, GlassStyle, glass_capsule, glass_park_scope,
    glass_scope_begin, glass_scope_sweep,
};
pub use hover_button::{
    COLLAPSE_CLEANUP_MS, CURSOR_EPSILON_PX, EXPAND_IN_MS, EXPAND_OUT_MS, HANDOFF_MS,
    HoverExpandTracker, HoverUpdate, INTENT_MS, SETTLE_WINDOW_MS, apply_hover, expand_icon_button,
    expand_icon_button_glass, schedule_collapse_cleanup,
};
pub use motion::{
    fade_in, fade_out, fade_slide_down, fade_slide_right, fade_slide_up, pulse_ring,
    rotating_chevron, untrack_window_activity,
};
pub use primitives::{
    DisclosureHeader, TooltipText, badge, banner, callout, card, chip, code, disabled_opacity,
    disclosure_header, divider, empty_state, field, focus_ring_inset_shadow, focus_ring_shadow,
    focusable_button, focusable_button_inset, h2, h3, icon, icon_button, kbd, menu_shadow,
    mono_font, muted, pill, section_heading, skeleton, strong,
};
pub use splitter::{Splitter, SplitterAxis, SplitterState};
pub use window_header::{
    WindowDragRegistry, WindowDragState, allow_window_drag, aux_window_header,
    aux_window_header_with_right, prevent_window_drag, window_drag_bar, window_drag_root,
    window_header_frame,
};
