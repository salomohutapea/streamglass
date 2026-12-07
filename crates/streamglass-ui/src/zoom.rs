//! Interface zoom (`View → Zoom In/Out/Actual Size`, ⌘+ ⌘- ⌘0, Settings → Appearance).
//!
//! The UI states its dimensions in design pixels through [`px`], which multiplies by the
//! current zoom factor, so every layout size, gap and font size follows the zoom. The
//! `gpui-kit` components size their text in rems, and their root view sets each window's rem
//! size from `theme.font_size` on every frame; [`change`] therefore re-applies the theme,
//! whose sizes are built with [`px`]. [`apply`] covers windows without that root view. Values measured from the screen (window size, pointer positions) are already
//! zoomed; convert them back to design pixels with [`logical`] before they feed a stored
//! size that is rendered through [`px`] again.
//!
//! The factor is process-wide because the zoom level is shared by every window, like the
//! Electron app's `ui-zoom.json`.

use std::sync::atomic::{AtomicU32, Ordering};

use gpui_kit::{App, Pixels, Window};

/// Default rem size in GPUI, scaled by the zoom factor.
const BASE_REM: f32 = 16.0;
/// Bounds that keep a corrupt preference from making the UI unusable.
const MIN_FACTOR: f32 = 0.5;
const MAX_FACTOR: f32 = 2.0;

/// `1.0f32.to_bits()`.
static FACTOR_BITS: AtomicU32 = AtomicU32::new(0x3f80_0000);

/// Current zoom factor (1.0 is actual size).
#[must_use]
pub fn factor() -> f32 {
    f32::from_bits(FACTOR_BITS.load(Ordering::Relaxed))
}

/// Clamp a requested factor to the supported range; non-finite values reset to 1.0.
#[must_use]
pub fn clamp_factor(factor: f32) -> f32 {
    if factor.is_finite() {
        factor.clamp(MIN_FACTOR, MAX_FACTOR)
    } else {
        1.0
    }
}

/// Set the process-wide zoom factor. Call [`apply_all`] afterwards to update open windows.
pub fn set_factor(factor: f32) {
    FACTOR_BITS.store(clamp_factor(factor).to_bits(), Ordering::Relaxed);
}

/// `design` pixels at `factor`.
#[must_use]
pub fn scaled(design: f32, factor: f32) -> f32 {
    design * factor
}

/// A design-pixel length at the current zoom. Use for every UI dimension and font size.
#[must_use]
pub fn px(design: f32) -> Pixels {
    gpui_kit::px(scaled(design, factor()))
}

/// A length that must not follow the zoom, such as space reserved for the macOS traffic
/// lights, which the system draws at a fixed size.
#[must_use]
pub fn fixed_px(screen: f32) -> Pixels {
    gpui_kit::px(screen)
}

/// Convert a screen measurement (window size, pointer position or delta) to design pixels.
#[must_use]
pub fn logical(screen: Pixels) -> f32 {
    f32::from(screen) / factor()
}

/// Scale `window`'s rem size so rem-based component text follows the zoom.
pub fn apply(window: &mut Window) {
    window.set_rem_size(gpui_kit::px(BASE_REM * factor()));
}

/// Step the saved zoom level (⌘+ ⌘- ⌘0 or the Settings buttons), persist it, and apply it to
/// every open window.
pub fn change(change: crate::prefs::ZoomChange, cx: &mut App) {
    let store = crate::store(cx);
    let next_factor = store.update(cx, |store, cx| {
        let before = store.prefs.ui_zoom;
        let after = store.prefs.step_ui_zoom(change);
        let target_factor = store.prefs.ui_zoom_factor();
        if (after - before).abs() < f32::EPSILON && (target_factor - factor()).abs() < 1e-4 {
            return None;
        }
        store.save_prefs();
        cx.notify();
        Some(target_factor)
    });
    let Some(factor) = next_factor else {
        return;
    };
    set_factor(factor);
    let mode = store.read(cx).prefs.theme;
    crate::theme::apply_streamglass_theme(mode, None, cx);
    apply_all(cx);
}

/// Apply the current factor to every open window and redraw them.
pub fn apply_all(cx: &mut App) {
    for handle in cx.windows() {
        let _ = handle.update(cx, |_, window, _| apply(window));
    }
    cx.refresh_windows();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factor_is_clamped_and_scales_design_pixels() {
        assert_eq!(clamp_factor(1.44), 1.44);
        assert_eq!(clamp_factor(10.0), MAX_FACTOR);
        assert_eq!(clamp_factor(0.1), MIN_FACTOR);
        assert_eq!(clamp_factor(f32::NAN), 1.0);
        assert_eq!(scaled(26.0, 1.0), 26.0);
        assert_eq!(scaled(10.0, 1.5), 15.0);
        assert_eq!(f32::from(fixed_px(14.0)), 14.0);
    }
}
