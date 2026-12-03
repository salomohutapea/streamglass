//! Utility windows (Phase 3.2): Tools (§3.E), Settings (§3.F), Connect a Device (§3.G) and
//! About (§3.I), plus the window layer that turns `AppStore::take_routes()` into windows.
//!
//! Use [`crate::window_options`] for sizes/chrome, `AppStore::windows`
//! ([`crate::state::WindowRegistry`]) for singletons, the 8-window cap and non-focus-stealing
//! breakpoint arrivals, and call [`crate::set_focused_menu_role`] on activation so the menu
//! bar reflects the focused window.
//!
//! [`open_route`] opens or routes the four utility windows and hands every other route
//! (rule editors, live breakpoints, detached inspector) back to the caller.
//! [`install_route_pump`] wires it to `StoreEvent::RouteRequested`.

pub mod about_window;
pub mod compare_diff;
pub mod connect_device;
pub mod daily_tools;
pub mod routing;
pub mod settings_window;
pub mod testing_tools;
pub mod tools_window;
pub mod traffic_tools;
pub mod ui;

pub use about_window::AboutWindow;
pub use compare_diff::ComparePanel;
pub use connect_device::ConnectDeviceWindow;
pub use daily_tools::DailyToolsPanel;
pub use routing::{
    WINDOW_LIMIT_MESSAGE, install_route_pump, is_utility_route, open_route, process_routes,
    unified_patch,
};
pub use settings_window::SettingsWindow;
pub use testing_tools::TestingToolsPanel;
pub use tools_window::ToolsWindow;
pub use traffic_tools::TrafficToolsPanel;
