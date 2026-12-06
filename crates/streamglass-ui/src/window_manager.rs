//! Multi-window routing and lifecycle manager for Streamglass.
//!
//! Translates every [`UtilityWindowRoute`] queued on [`AppStore`] into a GPUI window through
//! [`WindowRegistry::decide`] and [`app::window_options`], tracks open handles and weak view
//! references for existing-window navigation, keeps [`app::FocusedMenuRole`] in sync with
//! window activation and teardown, guards closing the live Breakpoints window while traffic is
//! held, and raises the main workbench window when an unsuppressed LAN approval arrives.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::button::ButtonVariant;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, Global, Render, WeakEntity, Window,
};

use crate::app;
use crate::bridge::{Toast, UtilityWindowRoute};
use crate::editors::{PausedWindow, RuleEditorMode, RuleEditorWindow};
use crate::inspector::DetachedInspectorWindow;
use crate::menu::MenuWindowRole;
use crate::overlays::security_prompts;
use crate::state::{AppStore, GlobalAppStore, StoreEvent, WindowKey, WindowOpenDecision};
use crate::windows::{
    AboutWindow, ConnectDeviceWindow, SettingsWindow, ToolsWindow, WINDOW_LIMIT_MESSAGE,
};

/// Map any window key to the native menu bar role used when that window is focused.
#[must_use]
pub fn menu_role_for_key(key: &WindowKey) -> MenuWindowRole {
    match key {
        WindowKey::Main => MenuWindowRole::Main,
        WindowKey::DetachedInspector { .. } => MenuWindowRole::Detached,
        WindowKey::Tools => MenuWindowRole::Tools,
        WindowKey::Breakpoints { .. }
        | WindowKey::Scripts { .. }
        | WindowKey::Paused
        | WindowKey::Settings
        | WindowKey::ConnectDevice
        | WindowKey::About => MenuWindowRole::Editor,
    }
}

/// Tracks unsuppressed pending LAN approvals so a `None -> Some` transition raises the main window.
#[derive(Debug, Default)]
pub struct LanActivationTracker {
    active_address: Option<String>,
}

impl LanActivationTracker {
    /// Observe the store and return `true` when an unsuppressed pending LAN request transitions
    /// from `None` to `Some`.
    pub fn observe(&mut self, store: &AppStore) -> bool {
        let next = security_prompts::pending_lan(store).map(|req| req.address.clone());
        self.observe_address(next)
    }

    /// Observe an already-computed unsuppressed pending LAN address.
    pub fn observe_address(&mut self, next: Option<String>) -> bool {
        let should_raise = self.active_address.is_none() && next.is_some();
        self.active_address = next;
        should_raise
    }
}

/// Weak references to open singleton views (windows wrap views in a gpui-component `Root`, so
/// handles cannot be downcast directly to the inner view entity).
#[derive(Default)]
struct ManagedViews {
    paused: Option<(WeakEntity<PausedWindow>, Arc<AtomicBool>)>,
    tools: Option<WeakEntity<ToolsWindow>>,
    settings: Option<WeakEntity<SettingsWindow>>,
    connect: Option<WeakEntity<ConnectDeviceWindow>>,
}

impl Global for ManagedViews {}

#[derive(Default)]
struct WindowManagerState {
    installed: bool,
    lan: LanActivationTracker,
}

impl Global for WindowManagerState {}

/// Install the store subscription that routes every `UtilityWindowRoute` and raises the main
/// window when an unsuppressed LAN approval arrives. Idempotent per GPUI `App`.
pub fn install(cx: &mut App) {
    if cx
        .try_global::<WindowManagerState>()
        .is_some_and(|state| state.installed)
    {
        return;
    }
    cx.default_global::<WindowManagerState>().installed = true;
    let store = app::store(cx);
    cx.subscribe(&store, |store, event: &StoreEvent, cx| match event {
        StoreEvent::RouteRequested(_) => drain_routes(cx),
        StoreEvent::Changed => {
            let next = security_prompts::pending_lan(store.read(cx)).map(|req| req.address.clone());
            let should_raise = cx
                .default_global::<WindowManagerState>()
                .lan
                .observe_address(next);
            if should_raise {
                activate_main_window(cx);
            }
        }
        _ => {}
    })
    .detach();
}

/// Register the main workbench window so it participates in menu-role tracking, close cleanup,
/// and LAN-approval activation.
pub fn register_main_window<V: Render + 'static>(
    handle: AnyWindowHandle,
    view: &Entity<V>,
    cx: &mut App,
) {
    attach_lifecycle(WindowKey::Main, handle, view, true, cx);
}

/// Raise and activate the main workbench window if it is open.
pub fn activate_main_window(cx: &mut App) {
    let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) else {
        return;
    };
    let Some(handle) = store.read(cx).windows.handle(&WindowKey::Main) else {
        return;
    };
    cx.activate(true);
    let _ = handle.update(cx, |_, window, _| window.activate_window());
}

/// Drain every queued route from [`AppStore::take_routes`] and dispatch it.
pub fn drain_routes(cx: &mut App) {
    let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) else {
        return;
    };
    let routes = store.update(cx, |s, _| s.take_routes());
    for route in routes {
        open_route(route, cx);
    }
}

/// Route a single [`UtilityWindowRoute`] through [`crate::state::WindowRegistry::decide`].
pub fn open_route(route: UtilityWindowRoute, cx: &mut App) {
    let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) else {
        return;
    };
    let decision = store.read(cx).windows.decide(&route);
    // A held request is waiting on the user: bring Streamglass forward even when another app
    // (a simulator, an IDE) is frontmost, so the Breakpoints window actually receives focus.
    if matches!(route, UtilityWindowRoute::Paused { .. })
        && matches!(
            decision,
            WindowOpenDecision::Existing { focus: true, .. }
                | WindowOpenDecision::OpenNew { focus: true }
        )
    {
        cx.activate(true);
    }
    match decision {
        WindowOpenDecision::Existing { handle, focus } => route_existing(handle, route, focus, cx),
        WindowOpenDecision::OpenNew { focus } => {
            if let Err(error) = open_new(route, focus, cx) {
                tracing::error!(%error, "failed to open Streamglass window");
            }
        }
        WindowOpenDecision::LimitReached => {
            store.update(cx, |s, cx| {
                s.push_toast(Toast::new(WINDOW_LIMIT_MESSAGE), None);
                cx.notify();
            });
        }
        WindowOpenDecision::Ignore => {}
    }
}

/// Close the currently active window (Cmd+W), honoring the live Breakpoints close guard.
pub fn close_active_window(cx: &mut App) {
    let Some(handle) = cx.active_window() else {
        return;
    };
    if cx.windows().len() == 1 {
        app::request_quit(cx);
        return;
    }
    let is_paused = cx
        .try_global::<GlobalAppStore>()
        .is_some_and(|g| g.0.read(cx).windows.key_of(handle) == Some(&WindowKey::Paused));
    if is_paused {
        let _ = handle.update(cx, |_, window, cx| {
            if try_close_paused(window, cx) {
                window.remove_window();
            }
        });
        return;
    }
    let _ = handle.update(cx, |_, window, cx| {
        unregister_window(window.window_handle(), cx);
        window.remove_window();
    });
}

fn route_existing(handle: AnyWindowHandle, route: UtilityWindowRoute, focus: bool, cx: &mut App) {
    let views = cx.try_global::<ManagedViews>();
    let paused = views
        .and_then(|v| v.paused.as_ref())
        .and_then(|(w, _)| w.upgrade());
    let tools = views
        .and_then(|v| v.tools.as_ref())
        .and_then(|w| w.upgrade());
    let settings = views
        .and_then(|v| v.settings.as_ref())
        .and_then(|w| w.upgrade());
    let connect = views
        .and_then(|v| v.connect.as_ref())
        .and_then(|w| w.upgrade());
    let _ = handle.update(cx, |_, window, cx| {
        match route {
            UtilityWindowRoute::Paused {
                token: Some(token), ..
            } => {
                if let Some(view) = paused {
                    view.update(cx, |v, cx| v.select_gate(&token, window, cx));
                }
            }
            UtilityWindowRoute::Tools { tool, record_id } => {
                if let Some(view) = tools {
                    view.update(cx, |v, cx| v.route(tool, record_id, window, cx));
                }
            }
            UtilityWindowRoute::Settings {
                section: Some(section),
            } => {
                if let Some(view) = settings {
                    view.update(cx, |v, cx| v.set_section(section, cx));
                }
            }
            UtilityWindowRoute::ConnectDevice { page: Some(page) } => {
                if let Some(view) = connect {
                    view.update(cx, |v, cx| v.set_page(page, cx));
                }
            }
            _ => {}
        }
        if focus {
            window.activate_window();
        }
    });
}

fn open_new(route: UtilityWindowRoute, focus: bool, cx: &mut App) -> anyhow::Result<()> {
    let key = WindowKey::from_route(&route);
    match route {
        UtilityWindowRoute::DetachedInspector { record_id } => {
            open_managed_window(key, focus, cx, move |window, cx| {
                DetachedInspectorWindow::new(record_id, window, cx)
            })?;
        }
        UtilityWindowRoute::Paused { token, .. } => {
            let (handle, view) = open_managed_window(key, focus, cx, move |window, cx| {
                let mut view = PausedWindow::new(window, cx);
                if let Some(token) = token {
                    view.select_gate(&token, window, cx);
                }
                view
            })?;
            let allow_close = Arc::new(AtomicBool::new(false));
            cx.default_global::<ManagedViews>().paused = Some((view.downgrade(), allow_close));
            // Override the default close hook with the pending-gate guard.
            let _ = handle.update(cx, |_, window, cx| {
                window.on_window_should_close(cx, |window, cx| {
                    if cx.windows().len() == 1 {
                        app::request_quit(cx);
                        false
                    } else {
                        try_close_paused(window, cx)
                    }
                });
            });
        }
        UtilityWindowRoute::Breakpoints { record_id } => {
            open_managed_window(key, focus, cx, move |window, cx| {
                RuleEditorWindow::new(RuleEditorMode::Breakpoints, record_id, window, cx)
            })?;
        }
        UtilityWindowRoute::Scripts { record_id } => {
            open_managed_window(key, focus, cx, move |window, cx| {
                RuleEditorWindow::new(RuleEditorMode::Scripts, record_id, window, cx)
            })?;
        }
        UtilityWindowRoute::Tools { tool, record_id } => {
            let (_, view) = open_managed_window(key, focus, cx, move |window, cx| {
                let mut view = ToolsWindow::new(tool, window, cx);
                if record_id.is_some() {
                    view.route(tool, record_id, window, cx);
                }
                view
            })?;
            cx.default_global::<ManagedViews>().tools = Some(view.downgrade());
        }
        UtilityWindowRoute::Settings { section } => {
            let (_, view) = open_managed_window(key, focus, cx, move |window, cx| {
                SettingsWindow::new(section, window, cx)
            })?;
            cx.default_global::<ManagedViews>().settings = Some(view.downgrade());
        }
        UtilityWindowRoute::ConnectDevice { page } => {
            let (_, view) = open_managed_window(key, focus, cx, move |window, cx| {
                ConnectDeviceWindow::new(page, window, cx)
            })?;
            cx.default_global::<ManagedViews>().connect = Some(view.downgrade());
        }
        UtilityWindowRoute::About => {
            open_managed_window(key, focus, cx, AboutWindow::new)?;
        }
    }
    Ok(())
}

fn open_managed_window<V: Render + 'static>(
    key: WindowKey,
    focus: bool,
    cx: &mut App,
    build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
) -> anyhow::Result<(AnyWindowHandle, Entity<V>)> {
    let mut options = app::window_options(key.kind(), cx);
    options.focus = focus;
    let (handle, view) = gpui_kit::open_window(options, cx, |window, cx| {
        crate::zoom::apply(window);
        cx.new(|cx| build(window, cx))
    })?;
    attach_lifecycle(key, handle, &view, focus, cx);
    Ok((handle, view))
}

fn attach_lifecycle<V: Render + 'static>(
    key: WindowKey,
    handle: AnyWindowHandle,
    view: &Entity<V>,
    focus: bool,
    cx: &mut App,
) {
    let role = menu_role_for_key(&key);
    let kind = key.kind();
    let store = app::store(cx);
    store.update(cx, |s, cx| {
        s.windows.register(key, handle);
        cx.emit(StoreEvent::MenuStateChanged);
        cx.notify();
    });
    if focus {
        app::set_focused_menu_role(role, cx);
    }
    let view_for_activation = view.clone();
    let _ = handle.update(cx, |_, window, cx| {
        view_for_activation.update(cx, |_, cx| {
            cx.observe_window_activation(window, move |_, window, cx| {
                if window.is_window_active() {
                    app::set_focused_menu_role(role, cx);
                } else if cx.active_window().is_none() {
                    app::set_focused_menu_role(MenuWindowRole::None, cx);
                }
            })
            .detach();
            // Remember size and position so the window reopens where the user left it.
            cx.observe_window_bounds(window, move |_, window, cx| {
                app::record_window_bounds(kind, window, cx);
            })
            .detach();
        });
        window.on_window_should_close(cx, |window, cx| {
            if cx.windows().len() == 1 {
                app::request_quit(cx);
                return false;
            }
            unregister_window(window.window_handle(), cx);
            true
        });
    });
    // Ensure programmatic closes (`window.remove_window()`) also clean up WindowRegistry and menus.
    cx.observe_release(view, move |_, cx| {
        unregister_window(handle, cx);
    })
    .detach();
}

/// Check whether the live Breakpoints window can close immediately; if traffic is still held,
/// prompt for confirmation on the window and return `false`.
fn try_close_paused(window: &mut Window, cx: &mut App) -> bool {
    use gpui_kit::component::WindowExt as _;

    let (view, allow_close) = match cx
        .try_global::<ManagedViews>()
        .and_then(|v| v.paused.clone())
    {
        Some((weak, flag)) => (weak.upgrade(), Some(flag)),
        None => (None, None),
    };
    if allow_close
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::SeqCst))
    {
        unregister_window(window.window_handle(), cx);
        return true;
    }
    let can_close = match (view, cx.try_global::<GlobalAppStore>()) {
        (Some(view), Some(store)) => view.read(cx).can_close_without_prompt(store.0.read(cx)),
        _ => true,
    };
    if can_close {
        unregister_window(window.window_handle(), cx);
        return true;
    }
    if window.has_active_dialog(cx) {
        return false;
    }
    window.open_alert_dialog(cx, move |dialog, _, _| {
        let allow_close = allow_close.clone();
        dialog
            .title("Close Breakpoints window?")
            .description(
                "Paused traffic will remain held until you reopen Breakpoints or pause capture.",
            )
            .ok_text("Close anyway")
            .ok_variant(ButtonVariant::Danger)
            .show_cancel(true)
            .on_ok(move |_, window, cx| {
                if let Some(flag) = &allow_close {
                    flag.store(true, Ordering::SeqCst);
                }
                unregister_window(window.window_handle(), cx);
                window.remove_window();
                true
            })
    });
    false
}

/// Remove a closing/closed window handle from [`crate::state::WindowRegistry`] and refresh the
/// focused menu role. Idempotent if the handle was already unregistered.
pub fn unregister_window(handle: AnyWindowHandle, cx: &mut App) {
    crate::components::glass::unregister_window(handle.window_id(), cx);
    let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) else {
        return;
    };
    let removed = store.update(cx, |s, cx| {
        let removed = s.windows.unregister(handle);
        if removed.is_some() {
            cx.emit(StoreEvent::MenuStateChanged);
            cx.notify();
        }
        removed
    });
    if let Some(key) = removed {
        if cx.has_global::<ManagedViews>() {
            let views = cx.global_mut::<ManagedViews>();
            match key {
                WindowKey::Paused => views.paused = None,
                WindowKey::Tools => views.tools = None,
                WindowKey::Settings => views.settings = None,
                WindowKey::ConnectDevice => views.connect = None,
                _ => {}
            }
        }
        let next_role = cx
            .active_window()
            .filter(|active| *active != handle)
            .and_then(|active| store.read(cx).windows.key_of(active).map(menu_role_for_key))
            .unwrap_or(MenuWindowRole::None);
        app::set_focused_menu_role(next_role, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ActiveOverlay;
    use streamglass_core::LanPendingRequest;

    fn lan(address: &str, denied: bool) -> LanPendingRequest {
        LanPendingRequest {
            address: address.into(),
            first_seen: 1.0,
            last_seen: 1.0,
            attempts: 1,
            denied,
        }
    }

    #[test]
    fn menu_roles_cover_every_window_key() {
        assert_eq!(menu_role_for_key(&WindowKey::Main), MenuWindowRole::Main);
        assert_eq!(
            menu_role_for_key(&WindowKey::DetachedInspector {
                record_id: "r".into()
            }),
            MenuWindowRole::Detached
        );
        assert_eq!(menu_role_for_key(&WindowKey::Tools), MenuWindowRole::Tools);
        for key in [
            WindowKey::Breakpoints { record_id: None },
            WindowKey::Scripts {
                record_id: Some("r".into()),
            },
            WindowKey::Paused,
            WindowKey::Settings,
            WindowKey::ConnectDevice,
            WindowKey::About,
        ] {
            assert_eq!(menu_role_for_key(&key), MenuWindowRole::Editor);
        }
    }

    #[test]
    fn lan_activation_raises_main_only_on_none_to_some_while_unsuppressed() {
        let mut tracker = LanActivationTracker::default();
        let mut store = AppStore::default();
        assert!(!tracker.observe(&store));

        // Denied LAN requests never raise.
        store.snapshot.lan_requests = vec![lan("192.0.2.10", true)];
        assert!(!tracker.observe(&store));

        // Suppressed during onboarding: does not raise yet.
        store.overlay = ActiveOverlay::Onboarding;
        store.snapshot.lan_requests.push(lan("192.0.2.11", false));
        assert!(!tracker.observe(&store));

        // Onboarding closes while pending LAN exists: raises once.
        store.overlay = ActiveOverlay::None;
        assert!(tracker.observe(&store));
        assert!(!tracker.observe(&store));

        // Cleared, then a new LAN request arrives: raises again.
        store.snapshot.lan_requests.clear();
        assert!(!tracker.observe(&store));
        store.snapshot.lan_requests.push(lan("192.0.2.12", false));
        assert!(tracker.observe(&store));
    }
}
