//! GPUI desktop presentation layer for Streamglass.
//!
//! This is the only library crate depending on `gpui-kit = "=0.12.0"`.
//!
//! Phase 3.1 foundation:
//! - [`theme`]: 1-to-1 design tokens, metrics, window specs and gpui-component theme sync.
//! - [`prefs`]: the 18 persisted `localStorage` preferences + UI zoom (`ui-preferences.json`).
//! - [`actions`]: every shortcut as a GPUI action, key contexts and key bindings.
//! - [`menu`]: the native macOS menu bar with `menu.mjs` enabled/checked rules.
//! - [`bridge`]: [`UiBackendBridge`] (engine boundary), [`UiEvent`] channel and [`MockBridge`].
//! - [`state`]: [`AppStore`] (filters, sort, ID selection, domain tree, windows, undo-delete).
//!
//! Phase 3.2 builds the views in [`workbench`], [`inspector`] (read-only), [`editors`],
//! [`windows`] and [`overlays`].

extern crate gpui_kit as gpui;

pub mod actions;
pub mod app;
pub mod bridge;
pub mod components;
pub mod editors;
pub mod inspector;
pub mod menu;
pub mod overlays;
pub mod prefs;
pub mod shell;
pub mod snapshot;
pub mod state;
pub mod theme;
pub mod window_manager;
pub mod windows;
pub mod workbench;
pub mod zoom;

pub use app::{
    EVENT_PUMP_INTERVAL, FocusedMenuRole, GlobalBridge, bridge, init_streamglass, launch_desktop,
    open_main_window, refresh_menus, register_app_actions, request_route, set_focused_menu_role,
    set_theme, store, window_options,
};
pub use bridge::{
    BridgeError, BridgeResult, EngineSnapshot, MockBridge, MockDeviceFeatures, SharedBridge,
    UiBackendBridge, UiEvent, UiEventReceiver, UiEventSink, UtilityWindowRoute, shared_rows,
    ui_event_channel,
};
pub use menu::{MenuState, MenuWindowRole, build_native_menus, install_native_menus};
pub use prefs::{UiPreferences, load_preferences, save_preferences};
pub use state::{AppStore, GlobalAppStore, StoreEvent};
pub use theme::{StreamglassPalette, ThemeMode, WindowKind, apply_streamglass_theme};
