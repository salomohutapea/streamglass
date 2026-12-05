//! macOS 26 Liquid Glass (`NSGlassEffectView`) and `NSVisualEffectView` surfaces for GPUI.
//!
//! Built on `gpui-fast` window composition (`Window::enable_window_composition` +
//! `Window::with_composition_surface`) so native backdrop views sit *above* GPUI's base
//! content (refracting scrolling traffic and chrome inside the app) and *below* a foreground
//! GPUI overlay view (drawing crisp icons, `HoverExpandTracker` labels, and hitboxes in the
//! same Core Animation `presentsWithTransaction` commit).
//!
//! When glass is disabled in preferences, macOS Reduce Transparency is active, the window is
//! headless (`screenshot-harness` / tests), or running off macOS, [`GlassCapsule`] transparently
//! falls back to standard GPUI background/border quads with zero layout change.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{
    AnyElement, App, BorderStyle, Bounds, CompositionSurfaceId, Corners, Edges, Element, ElementId,
    Global, GlobalElementId, HitboxBehavior, InspectorElementId, IntoElement, LayoutId, Pixels,
    SharedString, Window, WindowComposition, WindowCompositionSurface, WindowId,
};

use crate::state::GlobalAppStore;
use crate::theme::{ActiveStreamglassTheme, Color, ThemeMode};
use crate::zoom;

/// Which composition band a glass surface belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlassLayer {
    /// Main window chrome (`Toolbar`, `FilterBar`, `InspectorPanel`, `Sidebar`, floating `BulkBar`):
    /// above `base_surface`, below `chrome_fg_surface` and below `overlay_surface` menus/modals.
    Chrome,
    /// Overlay chrome (`CommandPalette`, `Toasts`): above `overlay_surface` backdrops and below
    /// `overlay_fg_surface`.
    Overlay,
}

/// Visual material style of a glass surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlassStyle {
    /// macOS 26 `NSGlassEffectViewStyleRegular`, falling back to `HUDWindow` / `Popover` vibrancy.
    Regular,
    /// macOS 26 `NSGlassEffectViewStyleClear`, falling back to `Popover` vibrancy.
    Clear,
    /// Sidebar material (`NSGlassEffectViewStyleRegular` on 26+, `NSVisualEffectMaterial::Sidebar` earlier).
    Sidebar,
}

/// Corner radius geometry for a glass surface (in window points).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GlassRadius {
    /// Full capsule (`height / 2.0` in points).
    Pill,
    /// Fixed design-pixel radius scaled by [`zoom::px`].
    Fixed(f32),
}

impl GlassRadius {
    /// Resolve corner radius in AppKit logical points given an element's already-zoomed height.
    #[must_use]
    pub fn resolve_pts(self, height_pts: f32) -> f64 {
        self.resolve_pts_at_factor(height_pts, zoom::factor())
    }

    /// Pure zoom-factor version for unit tests without mutating process-wide zoom state.
    #[must_use]
    pub(crate) fn resolve_pts_at_factor(self, height_pts: f32, factor: f32) -> f64 {
        let h = if height_pts.is_finite() {
            height_pts.max(0.0)
        } else {
            0.0
        };
        match self {
            Self::Pill => f64::from(h * 0.5),
            Self::Fixed(r) => {
                let scaled = if r.is_finite() {
                    zoom::scaled(r.max(0.0), factor)
                } else {
                    0.0
                };
                f64::from(scaled.min(h * 0.5))
            }
        }
    }
}

/// Configuration for one [`GlassCapsule`] instance and its GPUI fallback.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlassSpec {
    pub style: GlassStyle,
    pub radius: GlassRadius,
    pub tint: Option<Color>,
    pub layer: GlassLayer,
    /// Owning view scope tag used to park unmounted slots without disturbing retained sibling views.
    pub scope: &'static str,
    pub fallback_bg: Color,
    pub fallback_border: Option<Color>,
}

impl GlassSpec {
    /// Standard regular capsule pill in the Chrome layer.
    #[must_use]
    pub fn chrome_pill(
        scope: &'static str,
        fallback_bg: Color,
        fallback_border: Option<Color>,
    ) -> Self {
        Self {
            style: GlassStyle::Regular,
            radius: GlassRadius::Pill,
            tint: None,
            layer: GlassLayer::Chrome,
            scope,
            fallback_bg,
            fallback_border,
        }
    }

    /// Set an optional tint color.
    #[must_use]
    pub fn tint(mut self, color: Option<Color>) -> Self {
        self.tint = color;
        self
    }

    /// Set the material style.
    #[must_use]
    pub fn style(mut self, style: GlassStyle) -> Self {
        self.style = style;
        self
    }

    /// Set the corner radius mode.
    #[must_use]
    pub fn radius(mut self, radius: GlassRadius) -> Self {
        self.radius = radius;
        self
    }

    /// Set the composition layer.
    #[must_use]
    pub fn layer(mut self, layer: GlassLayer) -> Self {
        self.layer = layer;
        self
    }
    /// Whether the glass backs interactive controls (toolbar and inspector button groups, the
    /// bulk bar, Columns). Chrome capsules are controls; sidebars and overlay cards are not.
    #[must_use]
    pub fn is_interactive(&self) -> bool {
        self.layer == GlassLayer::Chrome && self.style != GlassStyle::Sidebar
    }
}

/// Returns `true` when native macOS glass surfaces should be used for rendering.
#[must_use]
pub fn is_active(cx: &App) -> bool {
    let pref_enabled = cx
        .try_global::<GlobalAppStore>()
        .is_some_and(|g| g.0.read(cx).prefs.glass_chrome);
    should_enable_glass(
        cfg!(target_os = "macos"),
        cfg!(feature = "screenshot-harness"),
        pref_enabled,
        macos::is_reduce_transparency_enabled(),
    )
}

/// Pure eligibility gate for unit testing and runtime checks.
#[must_use]
pub(crate) fn should_enable_glass(
    is_macos: bool,
    is_screenshot_harness: bool,
    pref_enabled: bool,
    reduce_transparency: bool,
) -> bool {
    is_macos && !is_screenshot_harness && pref_enabled && !reduce_transparency
}

// ---------------------------------------------------------------------------
// Per-window composition & slot state
// ---------------------------------------------------------------------------

struct GlassSlot {
    key: SharedString,
    scope: &'static str,
    layer: GlassLayer,
    surface: WindowCompositionSurface,
    native: Option<macos::NativeGlassView>,
    last_seen_gen: u64,
    parked: bool,
}

enum WindowCompositionState {
    Unavailable,
    Ready {
        chrome_fg: WindowCompositionSurface,
        overlay_fg: WindowCompositionSurface,
        overlay_id: CompositionSurfaceId,
        slots: Vec<GlassSlot>,
        scope_gens: HashMap<&'static str, u64>,
    },
}

struct WindowGlassState {
    composition: WindowCompositionState,
}

impl WindowGlassState {
    fn init(window: &mut Window) -> Self {
        let Ok(comp) = window.enable_window_composition() else {
            return Self {
                composition: WindowCompositionState::Unavailable,
            };
        };
        let overlay_id = comp.overlay_surface();
        let Ok(chrome_fg) = comp.create_gpui_surface(None) else {
            return Self {
                composition: WindowCompositionState::Unavailable,
            };
        };
        if comp.place_below(chrome_fg.id(), overlay_id).is_err() {
            let _ = comp.remove_surface(chrome_fg.id());
            return Self {
                composition: WindowCompositionState::Unavailable,
            };
        }
        let Ok(overlay_fg) = comp.create_gpui_surface(None) else {
            let _ = comp.remove_surface(chrome_fg.id());
            return Self {
                composition: WindowCompositionState::Unavailable,
            };
        };
        if comp.place_above(overlay_fg.id(), overlay_id).is_err() {
            let _ = comp.remove_surface(chrome_fg.id());
            let _ = comp.remove_surface(overlay_fg.id());
            return Self {
                composition: WindowCompositionState::Unavailable,
            };
        }
        Self {
            composition: WindowCompositionState::Ready {
                chrome_fg,
                overlay_fg,
                overlay_id,
                slots: Vec::new(),
                scope_gens: HashMap::new(),
            },
        }
    }

    fn begin_scope(&mut self, scope: &'static str) {
        if let WindowCompositionState::Ready { scope_gens, .. } = &mut self.composition {
            let entry = scope_gens.entry(scope).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }

    fn sweep_scope(&mut self, scope: &'static str) {
        if let WindowCompositionState::Ready {
            slots, scope_gens, ..
        } = &mut self.composition
        {
            let current = scope_gens.get(scope).copied().unwrap_or(0);
            for slot in slots.iter_mut() {
                if slot.scope == scope && slot.last_seen_gen < current {
                    park_slot(slot);
                }
            }
        }
    }

    fn park_scope(&mut self, scope: &'static str) {
        if let WindowCompositionState::Ready { slots, .. } = &mut self.composition {
            for slot in slots.iter_mut() {
                if slot.scope == scope {
                    park_slot(slot);
                }
            }
        }
    }

    fn park_all(&mut self) {
        if let WindowCompositionState::Ready { slots, .. } = &mut self.composition {
            for slot in slots.iter_mut() {
                park_slot(slot);
            }
        }
    }

    fn sync_appearance(&mut self, dark: bool) {
        if let WindowCompositionState::Ready { slots, .. } = &mut self.composition {
            for slot in slots.iter_mut() {
                if let Some(native) = &mut slot.native {
                    native.sync_appearance(dark);
                }
            }
        }
    }
}

fn park_slot(slot: &mut GlassSlot) {
    if slot.parked {
        return;
    }
    let _ = slot
        .surface
        .platform_surface()
        .and_then(|p| p.set_bounds(Bounds::default()));
    if let Some(native) = &mut slot.native {
        native.park();
    }
    slot.parked = true;
}

/// Pure scope-sweep helper exercised by unit tests without requiring a live GPUI window.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
struct SimSlot {
    key: &'static str,
    scope: &'static str,
    last_seen_gen: u64,
    parked: bool,
}

#[cfg(test)]
fn sweep_sim_slots(slots: &mut [SimSlot], scope: &'static str, current_gen: u64) {
    for slot in slots.iter_mut() {
        if slot.scope == scope && slot.last_seen_gen < current_gen {
            slot.parked = true;
        }
    }
}

/// Global registry mapping each open GPUI [`WindowId`] to its composition state.
#[derive(Default)]
pub struct WindowGlassRegistry {
    windows: HashMap<WindowId, Rc<RefCell<WindowGlassState>>>,
}

impl Global for WindowGlassRegistry {}

impl WindowGlassRegistry {
    fn ensure_window(window: &mut Window, cx: &mut App) -> Rc<RefCell<WindowGlassState>> {
        let id = window.window_handle().window_id();
        if let Some(existing) = cx
            .try_global::<Self>()
            .and_then(|reg| reg.windows.get(&id).cloned())
        {
            return existing;
        }
        let state = Rc::new(RefCell::new(WindowGlassState::init(window)));
        cx.default_global::<Self>()
            .windows
            .insert(id, state.clone());
        state
    }
}

/// Remove a closed window's composition state from [`WindowGlassRegistry`].
pub fn unregister_window(window_id: WindowId, cx: &mut App) {
    if cx.has_global::<WindowGlassRegistry>() {
        cx.global_mut::<WindowGlassRegistry>()
            .windows
            .remove(&window_id);
    }
}

/// Immediately park all native glass views across every open window (used when disabling glass).
pub fn park_all_windows(cx: &mut App) {
    let Some(reg) = cx.try_global::<WindowGlassRegistry>() else {
        return;
    };
    for state in reg.windows.values() {
        state.borrow_mut().park_all();
    }
}

/// Push an explicit `NSAppearance` update to every active glass view across open windows.
pub fn sync_appearance_all_windows(mode: ThemeMode, cx: &mut App) {
    let Some(reg) = cx.try_global::<WindowGlassRegistry>() else {
        return;
    };
    let dark = mode.is_dark();
    for state in reg.windows.values() {
        state.borrow_mut().sync_appearance(dark);
    }
}

// ---------------------------------------------------------------------------
// Scope lifecycle elements (safe under gpui-fast retained view caching)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum ScopeOp {
    Begin(&'static str),
    Sweep(&'static str),
    Park(&'static str),
}

/// Marks the start of a view's glass prepaint pass for `scope`.
/// Place at the start of a view's children when that view mounts conditional [`GlassCapsule`]s.
#[must_use]
pub fn glass_scope_begin(scope: &'static str) -> AnyElement {
    ScopeElement(ScopeOp::Begin(scope)).into_any_element()
}

/// Parks any [`GlassCapsule`] slots in `scope` that were not prepainted since [`glass_scope_begin`].
/// Place at the end of the same view's children so retained sibling views are unaffected.
#[must_use]
pub fn glass_scope_sweep(scope: &'static str) -> AnyElement {
    ScopeElement(ScopeOp::Sweep(scope)).into_any_element()
}

/// Immediately parks every glass slot in `scope` (for a parent hiding an optional child view).
#[must_use]
pub fn glass_park_scope(scope: &'static str) -> AnyElement {
    ScopeElement(ScopeOp::Park(scope)).into_any_element()
}

struct ScopeElement(ScopeOp);

impl Element for ScopeElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = gpui_kit::Style {
            position: gpui_kit::Position::Absolute,
            ..gpui_kit::Style::default()
        };
        style.size.width = gpui_kit::px(0.0).into();
        style.size.height = gpui_kit::px(0.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let id = window.window_handle().window_id();
        let Some(state) = cx
            .try_global::<WindowGlassRegistry>()
            .and_then(|reg| reg.windows.get(&id).cloned())
        else {
            return;
        };
        let mut state = state.borrow_mut();
        match self.0 {
            ScopeOp::Begin(scope) => state.begin_scope(scope),
            ScopeOp::Sweep(scope) => state.sweep_scope(scope),
            ScopeOp::Park(scope) => state.park_scope(scope),
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

// ---------------------------------------------------------------------------
// GlassCapsule element
// ---------------------------------------------------------------------------

/// Wrap `child` in a macOS 26 `NSGlassEffectView` (or macOS <=15 `NSVisualEffectView`) surface
/// with crisp foreground GPUI rendering above it, or standard GPUI background/border fallback.
#[must_use]
pub fn glass_capsule(
    slot_key: impl Into<SharedString>,
    spec: GlassSpec,
    child: impl IntoElement,
) -> AnyElement {
    GlassCapsule {
        slot_key: slot_key.into(),
        spec,
        child: child.into_any_element(),
    }
    .into_any_element()
}

struct GlassCapsule {
    slot_key: SharedString,
    spec: GlassSpec,
    child: AnyElement,
}

struct GlassPrepaint {
    fg_surface: Option<CompositionSurfaceId>,
}

impl GlassCapsule {
    fn acquire_and_update_slot(
        &self,
        comp: &WindowComposition<'_>,
        state: &mut WindowGlassState,
        bounds: Bounds<Pixels>,
        window: &Window,
        dark_mode: bool,
    ) -> Option<CompositionSurfaceId> {
        let WindowCompositionState::Ready {
            chrome_fg,
            overlay_fg,
            overlay_id,
            slots,
            scope_gens,
        } = &mut state.composition
        else {
            return None;
        };
        let fg_surface = match self.spec.layer {
            GlassLayer::Chrome => chrome_fg.id(),
            GlassLayer::Overlay => overlay_fg.id(),
        };
        let scope_gen = scope_gens.get(self.spec.scope).copied().unwrap_or(1);

        let idx = if let Some(idx) = slots
            .iter()
            .position(|s| s.key == self.slot_key && s.layer == self.spec.layer)
        {
            idx
        } else {
            let Ok(surface) = comp.create_native_surface() else {
                return None;
            };
            let place_ok = match self.spec.layer {
                GlassLayer::Chrome => comp.place_below(surface.id(), chrome_fg.id()).is_ok(),
                GlassLayer::Overlay => comp.place_above(surface.id(), *overlay_id).is_ok(),
            };
            if !place_ok {
                let _ = comp.remove_surface(surface.id());
                return None;
            }
            let Some(native) = surface
                .platform_surface()
                .ok()
                .and_then(|ps| ps.platform_handle().ok())
                .and_then(|handle| handle.downcast::<usize>().ok())
                .and_then(|ptr_val| macos::NativeGlassView::attach(*ptr_val, self.spec.style))
            else {
                let _ = comp.remove_surface(surface.id());
                return None;
            };
            slots.push(GlassSlot {
                key: self.slot_key.clone(),
                scope: self.spec.scope,
                layer: self.spec.layer,
                surface,
                native: Some(native),
                last_seen_gen: scope_gen,
                parked: false,
            });
            slots.len() - 1
        };

        let slot = &mut slots[idx];
        slot.scope = self.spec.scope;
        slot.last_seen_gen = scope_gen;

        let visible = bounds.intersect(&window.content_mask().bounds);
        if visible.is_empty() {
            park_slot(slot);
            return Some(fg_surface);
        }

        let device_bounds = visible.to_device_pixels(window.scale_factor());
        let _ = slot
            .surface
            .platform_surface()
            .and_then(|ps| ps.set_bounds(device_bounds));
        if let Some(native) = &mut slot.native {
            // The surface covers only the visible part; the material keeps its full size and is
            // offset inside it, so a clipped edge cuts the shape (and its corners) off instead of
            // re-rounding the visible remainder.
            let clip_pts = (
                f64::from(visible.size.width),
                f64::from(visible.size.height),
            );
            let frame_pts = (
                f64::from(bounds.origin.x - visible.origin.x),
                f64::from(bounds.origin.y - visible.origin.y),
                f64::from(bounds.size.width),
                f64::from(bounds.size.height),
            );
            let max_radius = (frame_pts.2.min(frame_pts.3) * 0.5).max(0.0);
            let radius_pts = self
                .spec
                .radius
                .resolve_pts(f32::from(bounds.size.height))
                .min(max_radius);
            native.update(
                clip_pts,
                frame_pts,
                radius_pts,
                self.spec.style,
                self.spec.tint,
                dark_mode,
                self.spec.is_interactive(),
            );
        }
        slot.parked = false;
        Some(fg_surface)
    }
}

impl Element for GlassCapsule {
    type RequestLayoutState = ();
    type PrepaintState = GlassPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let enabled = is_active(cx);
        let dark_mode = ActiveStreamglassTheme::mode(cx).is_dark();
        let state_rc = WindowGlassRegistry::ensure_window(window, cx);

        if !enabled {
            // Ensure an existing slot created before disabling glass is parked immediately.
            let mut state = state_rc.borrow_mut();
            if let WindowCompositionState::Ready { slots, .. } = &mut state.composition {
                for slot in slots.iter_mut() {
                    if slot.key == self.slot_key && slot.layer == self.spec.layer {
                        park_slot(slot);
                    }
                }
            }
            drop(state);
            self.child.prepaint(window, cx);
            return GlassPrepaint { fg_surface: None };
        }

        let Ok(comp) = window.enable_window_composition() else {
            self.child.prepaint(window, cx);
            return GlassPrepaint { fg_surface: None };
        };

        let frame = {
            let mut state = state_rc.borrow_mut();
            self.acquire_and_update_slot(&comp, &mut state, bounds, window, dark_mode)
        };

        if let Some(surface_id) = frame {
            let child = &mut self.child;
            let _ = window.with_composition_surface(surface_id, |window| {
                // Guarantee `GPUIOverlayView::hitTest:` owns pointer events inside this capsule so
                // the underlying `MacNativeSurface` never intercepts clicks, hovers, wheels, or cursor rects.
                window.insert_hitbox(bounds, HitboxBehavior::BlockMouse);
                child.prepaint(window, cx);
            });
            GlassPrepaint {
                fg_surface: Some(surface_id),
            }
        } else {
            self.child.prepaint(window, cx);
            GlassPrepaint { fg_surface: None }
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(surface_id) = prepaint.fg_surface {
            let child = &mut self.child;
            let _ = window.with_composition_surface(surface_id, |window| {
                child.paint(window, cx);
            });
            return;
        }

        let radius =
            gpui_kit::px(self.spec.radius.resolve_pts(f32::from(bounds.size.height)) as f32);
        let (border_widths, border_color) = match self.spec.fallback_border {
            Some(color) => (Edges::all(gpui_kit::px(1.0)), color.to_hsla()),
            None => (Edges::default(), gpui_kit::transparent_black()),
        };
        if self.spec.fallback_bg.a > 0 || self.spec.fallback_border.is_some() {
            window.paint_quad(gpui_kit::quad(
                bounds,
                Corners::all(radius),
                self.spec.fallback_bg.to_hsla(),
                border_widths,
                border_color,
                BorderStyle::Solid,
            ));
        }
        self.child.paint(window, cx);
    }
}

// ---------------------------------------------------------------------------
// macOS NSGlassEffectView / NSVisualEffectView FFI
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::CStr;
    use std::sync::OnceLock;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
    use objc2::{msg_send, sel};
    use objc2_app_kit::{
        NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSAutoresizingMaskOptions,
        NSColor, NSView, NSVisualEffectBlendingMode, NSVisualEffectMaterial, NSVisualEffectState,
        NSWorkspace,
    };
    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_quartz_core::kCACornerCurveContinuous;

    use super::GlassStyle;
    use crate::theme::Color;

    pub(super) fn is_reduce_transparency_enabled() -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceTransparency()
    }

    fn supports_liquid_glass() -> bool {
        static HAS_GLASS: OnceLock<bool> = OnceLock::new();
        *HAS_GLASS.get_or_init(|| AnyClass::get(c"NSGlassEffectView").is_some())
    }

    /// Flipped `NSView` host that ignores all pointer and VoiceOver hit tests so GPUI owns input
    /// and accessibility while AppKit renders the material view behind `chrome_fg_surface`.
    fn host_class() -> Option<&'static AnyClass> {
        const NAME: &CStr = c"StreamglassMaterialHost";
        if let Some(class) = AnyClass::get(NAME) {
            return Some(class);
        }
        let superclass = AnyClass::get(c"NSView")?;
        let mut builder = ClassBuilder::new(NAME, superclass)?;
        unsafe extern "C-unwind" fn flipped(_: &AnyObject, _: Sel) -> Bool {
            Bool::YES
        }
        unsafe extern "C-unwind" fn hit_test(_: &AnyObject, _: Sel, _: CGPoint) -> *mut AnyObject {
            std::ptr::null_mut()
        }
        unsafe extern "C-unwind" fn a11y_no(_: &AnyObject, _: Sel) -> Bool {
            Bool::NO
        }
        unsafe extern "C-unwind" fn a11y_yes(_: &AnyObject, _: Sel) -> Bool {
            Bool::YES
        }
        unsafe extern "C-unwind" fn a11y_empty_children(_: &AnyObject, _: Sel) -> *mut AnyObject {
            let Some(array) = AnyClass::get(c"NSArray") else {
                return std::ptr::null_mut();
            };
            // SAFETY: `+[NSArray array]` returns an empty autoreleased NSArray on the main thread.
            unsafe { msg_send![array, array] }
        }
        // SAFETY: Method signatures match `NSView` and `NSAccessibility` protocol selectors.
        unsafe {
            builder.add_method(
                sel!(isFlipped),
                flipped as unsafe extern "C-unwind" fn(_, _) -> _,
            );
            builder.add_method(
                sel!(hitTest:),
                hit_test as unsafe extern "C-unwind" fn(_, _, _) -> _,
            );
            builder.add_method(
                sel!(isAccessibilityElement),
                a11y_no as unsafe extern "C-unwind" fn(_, _) -> _,
            );
            builder.add_method(
                sel!(accessibilityIsIgnored),
                a11y_yes as unsafe extern "C-unwind" fn(_, _) -> _,
            );
            builder.add_method(
                sel!(accessibilityChildren),
                a11y_empty_children as unsafe extern "C-unwind" fn(_, _) -> _,
            );
            builder.add_method(
                sel!(accessibilityChildrenInNavigationOrder),
                a11y_empty_children as unsafe extern "C-unwind" fn(_, _) -> _,
            );
            builder.add_method(
                sel!(accessibilityHitTest:),
                hit_test as unsafe extern "C-unwind" fn(_, _, _) -> _,
            );
        }
        Some(builder.register())
    }

    fn cg_rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
        CGRect {
            origin: CGPoint { x, y },
            size: CGSize {
                width: w,
                height: h,
            },
        }
    }

    fn ns_color(color: Color) -> Retained<NSColor> {
        NSColor::colorWithSRGBRed_green_blue_alpha(
            f64::from(color.r) / 255.0,
            f64::from(color.g) / 255.0,
            f64::from(color.b) / 255.0,
            f64::from(color.a) / 255.0,
        )
    }

    fn visual_effect_material(style: GlassStyle) -> NSVisualEffectMaterial {
        match style {
            GlassStyle::Regular => NSVisualEffectMaterial::HUDWindow,
            GlassStyle::Clear => NSVisualEffectMaterial::Popover,
            GlassStyle::Sidebar => NSVisualEffectMaterial::Sidebar,
        }
    }

    fn glass_style_code(style: GlassStyle) -> isize {
        match style {
            GlassStyle::Clear => 1,
            GlassStyle::Regular | GlassStyle::Sidebar => 0,
        }
    }

    pub(super) struct NativeGlassView {
        host: Retained<AnyObject>,
        material_view: Retained<AnyObject>,
        is_glass: bool,
        has_set_style: bool,
        has_set_tint: bool,
        has_set_interactive: bool,
        last_interactive: Option<bool>,
        last_geometry: Option<((f64, f64), (f64, f64, f64, f64))>,
        last_radius: Option<f64>,
        last_style: Option<GlassStyle>,
        last_tint: Option<Option<Color>>,
        last_dark: Option<bool>,
        last_alpha: Option<f64>,
    }

    impl NativeGlassView {
        pub(super) fn attach(container_ptr: usize, style: GlassStyle) -> Option<Self> {
            if container_ptr == 0 {
                return None;
            }
            let container = container_ptr as *mut NSView;
            let host_cls = host_class()?;
            let is_glass = supports_liquid_glass();
            let material_cls = if is_glass {
                AnyClass::get(c"NSGlassEffectView")?
            } else {
                AnyClass::get(c"NSVisualEffectView")?
            };

            // SAFETY: `container_ptr` is the live `MacNativeSurface` `NSView` handle from
            // `gpui-fast-macos` on the main thread; all view creation and subview setup happen on
            // the main thread.
            unsafe {
                let container_ref = container.as_ref()?;
                let bounds: CGRect = msg_send![container_ref, bounds];
                let autoresize = NSAutoresizingMaskOptions::ViewWidthSizable
                    | NSAutoresizingMaskOptions::ViewHeightSizable;

                let host_alloc: *mut AnyObject = msg_send![host_cls, alloc];
                let host_ptr: *mut AnyObject = msg_send![host_alloc, initWithFrame: bounds];
                let host = Retained::from_raw(host_ptr)?;
                let _: () = msg_send![&*host, setAutoresizingMask: autoresize];
                let _: () = msg_send![&*host, setWantsLayer: Bool::YES];
                // The host is the visible clip; the material inside may extend past it.
                let host_layer: *mut AnyObject = msg_send![&*host, layer];
                if let Some(host_layer) = host_layer.as_ref() {
                    let _: () = msg_send![host_layer, setMasksToBounds: Bool::YES];
                }

                let mat_alloc: *mut AnyObject = msg_send![material_cls, alloc];
                let mat_ptr: *mut AnyObject = msg_send![mat_alloc, initWithFrame: bounds];
                let material_view = Retained::from_raw(mat_ptr)?;
                let _: () = msg_send![
                    &*material_view,
                    setAutoresizingMask: NSAutoresizingMaskOptions::ViewNotSizable
                ];
                let _: () = msg_send![&*material_view, setWantsLayer: Bool::YES];

                let has_set_style: bool =
                    msg_send![&*material_view, respondsToSelector: sel!(setStyle:)];
                let has_set_tint: bool =
                    msg_send![&*material_view, respondsToSelector: sel!(setTintColor:)];
                // macOS 27 `effectIsInteractive`: Apple's hover highlight and press response.
                let has_set_interactive: bool =
                    msg_send![&*material_view, respondsToSelector: sel!(setEffectIsInteractive:)];

                if is_glass {
                    if has_set_style {
                        let _: () = msg_send![&*material_view, setStyle: glass_style_code(style)];
                    }
                } else {
                    let _: () =
                        msg_send![&*material_view, setMaterial: visual_effect_material(style)];
                    let _: () = msg_send![
                        &*material_view,
                        setBlendingMode: NSVisualEffectBlendingMode::WithinWindow
                    ];
                    let _: () = msg_send![&*material_view, setState: NSVisualEffectState::Active];
                    let layer: *mut AnyObject = msg_send![&*material_view, layer];
                    if let Some(layer) = layer.as_ref() {
                        let _: () = msg_send![layer, setMasksToBounds: Bool::YES];
                        let _: () = msg_send![layer, setCornerCurve: kCACornerCurveContinuous];
                    }
                }

                // Start visible at alpha 0 so AppKit builds backdrop layers upfront without flashing.
                let _: () = msg_send![&*material_view, setAlphaValue: 0.0f64];
                let _: () = msg_send![&*host, addSubview: &*material_view];
                let _: () = msg_send![container_ref, addSubview: &*host];
                let _: () = msg_send![&*material_view, displayIfNeeded];

                Some(Self {
                    host,
                    material_view,
                    is_glass,
                    has_set_style,
                    has_set_tint,
                    has_set_interactive,
                    last_interactive: None,
                    last_geometry: None,
                    last_radius: None,
                    last_style: Some(style),
                    last_tint: None,
                    last_dark: None,
                    last_alpha: Some(0.0),
                })
            }
        }

        pub(super) fn sync_appearance(&mut self, dark: bool) {
            if self.last_dark == Some(dark) {
                return;
            }
            self.last_dark = Some(dark);
            // SAFETY: `host` is a live `NSView` on the main thread; `NSAppearance` is cached by AppKit.
            unsafe {
                let name = if dark {
                    NSAppearanceNameDarkAqua
                } else {
                    NSAppearanceNameAqua
                };
                if let Some(appearance) = NSAppearance::appearanceNamed(name) {
                    let _: () = msg_send![&*self.host, setAppearance: &*appearance];
                }
            }
        }

        pub(super) fn update(
            &mut self,
            clip_pts: (f64, f64),
            frame_pts: (f64, f64, f64, f64),
            radius_pts: f64,
            style: GlassStyle,
            tint: Option<Color>,
            dark: bool,
            interactive: bool,
        ) {
            self.sync_appearance(dark);
            let mut layout_changed = false;

            // SAFETY: `host` and `material_view` are live `NSView`/`NSGlassEffectView`/`NSVisualEffectView`
            // instances retained by `self` on the main thread.
            unsafe {
                if self.last_style != Some(style) {
                    self.last_style = Some(style);
                    if self.is_glass {
                        if self.has_set_style {
                            let _: () =
                                msg_send![&*self.material_view, setStyle: glass_style_code(style)];
                        }
                    } else {
                        let _: () = msg_send![&*self.material_view, setMaterial: visual_effect_material(style)];
                    }
                }

                if self.last_tint != Some(tint) {
                    self.last_tint = Some(tint);
                    if self.is_glass && self.has_set_tint {
                        match tint {
                            Some(color) => {
                                let ns = ns_color(color);
                                let _: () = msg_send![&*self.material_view, setTintColor: &*ns];
                            }
                            None => {
                                let nil: *const AnyObject = std::ptr::null();
                                let _: () = msg_send![&*self.material_view, setTintColor: nil];
                            }
                        }
                    }
                }

                if self.last_interactive != Some(interactive) {
                    self.last_interactive = Some(interactive);
                    if self.is_glass && self.has_set_interactive {
                        let flag = Bool::new(interactive);
                        let _: () = msg_send![&*self.material_view, setEffectIsInteractive: flag];
                    }
                }

                if self.last_geometry != Some((clip_pts, frame_pts)) {
                    self.last_geometry = Some((clip_pts, frame_pts));
                    let clip = cg_rect(0.0, 0.0, clip_pts.0, clip_pts.1);
                    let frame = cg_rect(frame_pts.0, frame_pts.1, frame_pts.2, frame_pts.3);
                    let _: () = msg_send![&*self.host, setFrame: clip];
                    let _: () = msg_send![&*self.material_view, setFrame: frame];
                    layout_changed = true;
                }

                if self.last_radius != Some(radius_pts) {
                    self.last_radius = Some(radius_pts);
                    if self.is_glass {
                        let _: () = msg_send![&*self.material_view, setCornerRadius: radius_pts];
                    } else {
                        let layer: *mut AnyObject = msg_send![&*self.material_view, layer];
                        if let Some(layer) = layer.as_ref() {
                            let _: () = msg_send![layer, setCornerRadius: radius_pts];
                        }
                    }
                    layout_changed = true;
                }

                if self.last_alpha != Some(1.0) {
                    self.last_alpha = Some(1.0);
                    let _: () = msg_send![&*self.material_view, setAlphaValue: 1.0f64];
                }

                if layout_changed {
                    let _: () = msg_send![&*self.material_view, layoutSubtreeIfNeeded];
                    let _: () = msg_send![&*self.material_view, displayIfNeeded];
                }
            }
        }

        pub(super) fn park(&mut self) {
            if self.last_alpha == Some(0.0) {
                return;
            }
            self.last_alpha = Some(0.0);
            self.last_geometry = None;
            // SAFETY: Parks at zero alpha and zero frame without `setHidden:` so AppKit keeps the
            // glass backdrop layers warm and avoids an unrefracted flash on re-show.
            unsafe {
                let _: () = msg_send![&*self.material_view, setAlphaValue: 0.0f64];
                let zero = cg_rect(0.0, 0.0, 0.0, 0.0);
                let _: () = msg_send![&*self.host, setFrame: zero];
                let _: () = msg_send![&*self.material_view, setFrame: zero];
            }
        }
    }

    impl Drop for NativeGlassView {
        fn drop(&mut self) {
            // SAFETY: Detaches views on Drop on the main thread.
            unsafe {
                let _: () = msg_send![&*self.material_view, removeFromSuperview];
                let _: () = msg_send![&*self.host, removeFromSuperview];
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod macos {
    use super::GlassStyle;
    use crate::theme::Color;

    pub(super) fn is_reduce_transparency_enabled() -> bool {
        false
    }

    pub(super) struct NativeGlassView;

    impl NativeGlassView {
        pub(super) fn attach(_container_ptr: usize, _style: GlassStyle) -> Option<Self> {
            None
        }

        pub(super) fn sync_appearance(&mut self, _dark: bool) {}

        pub(super) fn update(
            &mut self,
            _clip_pts: (f64, f64),
            _frame_pts: (f64, f64, f64, f64),
            _radius_pts: f64,
            _style: GlassStyle,
            _tint: Option<Color>,
            _dark: bool,
            _interactive: bool,
        ) {
        }

        pub(super) fn park(&mut self) {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_radius_resolves_pill_and_fixed_under_zoom() {
        assert_eq!(GlassRadius::Pill.resolve_pts_at_factor(36.0, 1.0), 18.0);
        assert_eq!(
            GlassRadius::Fixed(10.0).resolve_pts_at_factor(100.0, 1.0),
            10.0
        );
        assert_eq!(
            GlassRadius::Fixed(50.0).resolve_pts_at_factor(30.0, 1.0),
            15.0
        );
        assert_eq!(GlassRadius::Pill.resolve_pts_at_factor(f32::NAN, 1.0), 0.0);
        assert_eq!(
            GlassRadius::Fixed(10.0).resolve_pts_at_factor(100.0, 1.5),
            15.0
        );
        assert_eq!(
            GlassRadius::Fixed(10.0).resolve_pts_at_factor(100.0, 0.5),
            5.0
        );
    }

    #[test]
    fn scope_sweep_only_parks_unseen_slots_in_matching_scope() {
        let mut slots = vec![
            SimSlot {
                key: "tb-cap-records",
                scope: "tb",
                last_seen_gen: 1,
                parked: false,
            },
            SimSlot {
                key: "tb-status",
                scope: "tb",
                last_seen_gen: 2,
                parked: false,
            },
            SimSlot {
                key: "tbl-bulk-bar",
                scope: "tbl",
                last_seen_gen: 1,
                parked: false,
            },
        ];

        // Sweeping scope "tb" at gen 2 parks stale "tb-cap-records" without disturbing retained "tbl-bulk-bar".
        sweep_sim_slots(&mut slots, "tb", 2);
        assert!(slots[0].parked);
        assert!(!slots[1].parked);
        assert!(!slots[2].parked);

        // Sweeping scope "tbl" at gen 2 parks "tbl-bulk-bar".
        sweep_sim_slots(&mut slots, "tbl", 2);
        assert!(slots[2].parked);
    }

    #[test]
    fn fallback_gate_respects_platform_harness_pref_and_reduce_transparency() {
        assert!(should_enable_glass(true, false, true, false));
        assert!(!should_enable_glass(false, false, true, false));
        assert!(!should_enable_glass(true, true, true, false));
        assert!(!should_enable_glass(true, false, false, false));
        assert!(!should_enable_glass(true, false, true, true));
    }
}
