//! Desktop application launcher, globals, action routing, and foreground event pump.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::AllAssets;
use gpui_kit::{
    Action, App, AppContext as _, Bounds, Entity, Global, PromptLevel, TitlebarOptions, Window,
    WindowBounds, WindowOptions, point, px, size,
};

use crate::actions;
use crate::actions::{
    BringAllToFront, CloseWindow, Hide, HideOthers, Minimize, OpenAbout, OpenAgentSettings,
    OpenAssertions, OpenBlock, OpenBreakpoints, OpenCodecs, OpenCompare, OpenConnectDevice,
    OpenCustomFields, OpenJourneys, OpenMapLocal, OpenMapRemote, OpenNetworkConditioner, OpenNotes,
    OpenPausedBreakpoints, OpenRepeat, OpenReplay, OpenRewrite, OpenSavedFilters,
    OpenSavedSessions, OpenScenarios, OpenScripts, OpenSettings, OpenTools, OpenWorkspaces, Quit,
    SetupAndroidDevice, SetupAndroidEmulator, SetupIosDevice, SetupIosSimulator, SetupThisMac,
    ShowAll, ThemeDark, ThemeLight, ToggleFullScreen, ToggleTheme, WindowZoom, ZoomIn, ZoomOut,
    ZoomReset,
};
use crate::bridge::{
    SettingsSection, SetupPage, SharedBridge, ToolId, UiBackendBridge, UiEventReceiver,
    UtilityWindowRoute,
};
use crate::inspector::InspectorPanel;
use crate::menu::{self, MenuState, MenuWindowRole};
use crate::overlays::OverlayHost;
use crate::prefs::{self, ZoomChange};
use crate::state::{AppStore, GlobalAppStore, StoreEvent};
use crate::theme::{self, ThemeMode, WindowKind};
use crate::window_manager;
use crate::workbench::WorkbenchRoot;

/// How often the foreground drains engine events (one frame at 60 Hz).
pub const EVENT_PUMP_INTERVAL: Duration = Duration::from_millis(16);

/// Global handle to the engine bridge.
#[derive(Clone)]
pub struct GlobalBridge(pub SharedBridge);

impl Global for GlobalBridge {}

/// Role of the focused window for menu-state computation; windows update it on activation.
#[derive(Clone, Copy, Default)]
pub struct FocusedMenuRole(pub MenuWindowRole);

impl Global for FocusedMenuRole {}

/// Cached menu capabilities so redundant NSMenu rebuilds are skipped on incoming traffic.
#[derive(Default)]
struct LastInstalledMenuState(Option<MenuState>);

impl Global for LastInstalledMenuState {}

#[derive(Default)]
struct QuitInProgress(bool);
impl Global for QuitInProgress {}

/// Restore owned proxies before quitting, keeping the app open if restoration fails.
pub fn request_quit(cx: &mut App) {
    if cx
        .try_global::<QuitInProgress>()
        .is_some_and(|state| state.0)
    {
        return;
    }
    cx.set_global(QuitInProgress(true));
    let bridge = bridge(cx);
    let executor = cx.background_executor().clone();
    cx.spawn(async move |cx| {
        let work_bridge = bridge.clone();
        let result = executor.spawn(async move { work_bridge.prepare_quit() }).await;
        let (targets, errors) = match result {
            Ok(result) => (result.remaining_proxy_targets, result.errors),
            Err(error) => (Vec::new(), vec![error.to_string()]),
        };
        let quit = if targets.is_empty() && errors.is_empty() {
            true
        } else {
            let message = if targets.iter().any(|target| target.starts_with("mac:")) {
                "Mac proxy settings could not be fully restored"
            } else if targets.iter().any(|target| target.starts_with("android:")) {
                "Some Android settings could not be restored"
            } else {
                "Proxy restoration could not be confirmed"
            };
            let detail = format!("Your proxy settings may still point to Streamglass. Keep the app open and restore them in Device Setup or system settings.\n{}", errors.join("\n"));
            let prompt = cx.update(|cx| {
                window_manager::activate_main_window(cx);
                cx.active_window().and_then(|handle| handle.update(cx, |_, window, cx| {
                    window.prompt(PromptLevel::Warning, message, Some(&detail), &["Keep Open", "Quit Anyway"], cx)
                }).ok())
            });
            match prompt {
                Some(answer) => answer.await == Ok(1),
                None => false,
            }
        };
        if quit {
            let _ = cx.update(|cx| cx.quit());
        } else {
            if let Err(error) = executor.spawn(async move { bridge.resume_after_cancelled_quit() }).await {
                tracing::warn!(%error, "failed to resume monitoring after cancelled quit");
            }
            let _ = cx.update(|cx| cx.set_global(QuitInProgress(false)));
        }
    }).detach();
}

/// Return the shared engine bridge.
#[must_use]
pub fn bridge(cx: &App) -> SharedBridge {
    cx.global::<GlobalBridge>().0.clone()
}

/// Return the shared store entity.
#[must_use]
pub fn store(cx: &App) -> Entity<AppStore> {
    cx.global::<GlobalAppStore>().0.clone()
}

/// Window options for a Streamglass window kind: spec size centered, min size, hidden-inset
/// transparent titlebar with the Electron traffic-light position.
#[must_use]
pub fn window_options(kind: WindowKind, cx: &App) -> WindowOptions {
    let spec = kind.spec();
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(spec.width), px(spec.height)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some(spec.title.into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(spec.traffic_light.0), px(spec.traffic_light.1))),
        }),
        // The app draws every header itself and moves the window with `Window::start_window_move`
        // (see `components::window_header`); AppKit must not claim or delay titlebar clicks.
        app_owns_titlebar_drag: true,
        window_min_size: spec.min_size.map(|(w, h)| size(px(w), px(h))),
        is_resizable: spec.resizable,
        is_minimizable: spec.minimizable,
        ..WindowOptions::default()
    }
}

/// Rebuild the native menu bar from the store and the focused window role when capabilities
/// change.
pub fn refresh_menus(cx: &mut App) {
    let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) else {
        return;
    };
    let role = cx
        .try_global::<FocusedMenuRole>()
        .map(|r| r.0)
        .unwrap_or_default();
    let state = MenuState::from_store(store.read(cx), role);
    if cx.try_global::<LastInstalledMenuState>().and_then(|g| g.0) == Some(state) {
        return;
    }
    cx.set_global(LastInstalledMenuState(Some(state)));
    menu::install_native_menus(&state, cx);
}

/// Record which kind of window is focused and refresh the menu bar.
pub fn set_focused_menu_role(role: MenuWindowRole, cx: &mut App) {
    cx.set_global(FocusedMenuRole(role));
    refresh_menus(cx);
}

/// Queue a utility-window route; the window manager opens or focuses it per
/// [`crate::state::WindowRegistry::decide`].
pub fn request_route(route: UtilityWindowRoute, cx: &mut App) {
    let store = store(cx);
    store.update(cx, |store, cx| {
        store.pending_routes.push_back(route.clone());
        cx.emit(StoreEvent::RouteRequested(route));
        cx.notify();
    });
}

/// Switch the theme everywhere and persist it.
pub fn set_theme(mode: ThemeMode, cx: &mut App) {
    theme::apply_streamglass_theme(mode, None, cx);
    let store = store(cx);
    store.update(cx, |store, cx| {
        store.set_theme(mode);
        cx.emit(StoreEvent::MenuStateChanged);
        cx.notify();
    });
    refresh_menus(cx);
}

fn with_active_window(cx: &mut App, f: impl FnOnce(&mut Window) + 'static) {
    if let Some(handle) = cx.active_window() {
        let _ = handle.update(cx, |_, window, _| f(window));
    }
}

fn on_route<A: Action>(cx: &mut App, route: UtilityWindowRoute) {
    cx.on_action(move |_: &A, cx| request_route(route.clone(), cx));
}

fn on_tool<A: Action>(cx: &mut App, tool: ToolId) {
    on_route::<A>(
        cx,
        UtilityWindowRoute::Tools {
            tool: Some(tool),
            record_id: None,
        },
    );
}

/// App-level action handlers (native roles, theme, zoom, window routes).
pub fn register_app_actions(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| request_quit(cx));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &BringAllToFront, cx| cx.activate(true));
    cx.on_action(|_: &Minimize, cx| with_active_window(cx, |w| w.minimize_window()));
    cx.on_action(|_: &WindowZoom, cx| with_active_window(cx, |w| w.zoom_window()));
    cx.on_action(|_: &ToggleFullScreen, cx| with_active_window(cx, |w| w.toggle_fullscreen()));
    cx.on_action(|_: &CloseWindow, cx| window_manager::close_active_window(cx));

    cx.on_action(|_: &ThemeLight, cx| set_theme(ThemeMode::Light, cx));
    cx.on_action(|_: &ThemeDark, cx| set_theme(ThemeMode::Dark, cx));
    cx.on_action(|_: &ToggleTheme, cx| {
        let mode = store(cx).read(cx).prefs.theme.toggled();
        set_theme(mode, cx);
    });

    let zoom = |change: ZoomChange| {
        move |cx: &mut App| {
            let store = store(cx);
            store.update(cx, |store, cx| {
                store.prefs.step_ui_zoom(change);
                store.save_prefs();
                cx.notify();
            });
            cx.refresh_windows();
        }
    };
    let zoom_in = zoom(ZoomChange::In);
    let zoom_out = zoom(ZoomChange::Out);
    let zoom_reset = zoom(ZoomChange::Reset);
    cx.on_action(move |_: &ZoomIn, cx| zoom_in(cx));
    cx.on_action(move |_: &ZoomOut, cx| zoom_out(cx));
    cx.on_action(move |_: &ZoomReset, cx| zoom_reset(cx));

    on_route::<OpenAbout>(cx, UtilityWindowRoute::About);
    on_route::<OpenSettings>(cx, UtilityWindowRoute::Settings { section: None });
    on_route::<OpenAgentSettings>(
        cx,
        UtilityWindowRoute::Settings {
            section: Some(SettingsSection::Agent),
        },
    );
    on_route::<OpenConnectDevice>(cx, UtilityWindowRoute::ConnectDevice { page: None });
    on_route::<SetupThisMac>(
        cx,
        UtilityWindowRoute::ConnectDevice {
            page: Some(SetupPage::Mac),
        },
    );
    on_route::<SetupIosSimulator>(
        cx,
        UtilityWindowRoute::ConnectDevice {
            page: Some(SetupPage::IosSimulator),
        },
    );
    on_route::<SetupIosDevice>(
        cx,
        UtilityWindowRoute::ConnectDevice {
            page: Some(SetupPage::IosDevice),
        },
    );
    on_route::<SetupAndroidEmulator>(
        cx,
        UtilityWindowRoute::ConnectDevice {
            page: Some(SetupPage::AndroidEmulator),
        },
    );
    on_route::<SetupAndroidDevice>(
        cx,
        UtilityWindowRoute::ConnectDevice {
            page: Some(SetupPage::AndroidDevice),
        },
    );
    on_route::<OpenBreakpoints>(cx, UtilityWindowRoute::Breakpoints { record_id: None });
    on_route::<OpenScripts>(cx, UtilityWindowRoute::Scripts { record_id: None });
    on_route::<OpenPausedBreakpoints>(
        cx,
        UtilityWindowRoute::Paused {
            token: None,
            automatic: false,
        },
    );
    on_route::<OpenTools>(
        cx,
        UtilityWindowRoute::Tools {
            tool: None,
            record_id: None,
        },
    );

    on_tool::<OpenSavedSessions>(cx, ToolId::Sessions);
    on_tool::<OpenMapLocal>(cx, ToolId::MapLocal);
    on_tool::<OpenMapRemote>(cx, ToolId::MapRemote);
    on_tool::<OpenRewrite>(cx, ToolId::Rewrite);
    on_tool::<OpenBlock>(cx, ToolId::Block);
    on_tool::<OpenNetworkConditioner>(cx, ToolId::NetworkConditioner);
    on_tool::<OpenJourneys>(cx, ToolId::Journeys);
    on_tool::<OpenCustomFields>(cx, ToolId::CustomFields);
    on_tool::<OpenAssertions>(cx, ToolId::Assertions);
    on_tool::<OpenRepeat>(cx, ToolId::Repeat);
    on_tool::<OpenSavedFilters>(cx, ToolId::SavedFilters);
    on_tool::<OpenNotes>(cx, ToolId::Notes);
    on_tool::<OpenCompare>(cx, ToolId::Compare);
    on_tool::<OpenReplay>(cx, ToolId::Replay);
    on_tool::<OpenScenarios>(cx, ToolId::Scenarios);
    on_tool::<OpenWorkspaces>(cx, ToolId::Workspaces);
    on_tool::<OpenCodecs>(cx, ToolId::Codecs);
}

/// Drain engine events on the foreground executor and fold them into the store.
fn spawn_event_pump(rx: UiEventReceiver, store: Entity<AppStore>, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(EVENT_PUMP_INTERVAL).await;
            let Some(events) = rx.try_drain() else {
                break;
            };
            if events.is_empty() {
                continue;
            }
            cx.update(|cx| {
                store.update(cx, |store, cx| {
                    let mut emitted = Vec::new();
                    for event in events {
                        for store_event in store.apply_event(event) {
                            if !emitted.contains(&store_event) {
                                emitted.push(store_event);
                            }
                        }
                    }
                    for store_event in emitted {
                        cx.emit(store_event);
                    }
                    cx.notify();
                });
            });
        }
    })
    .detach();
}

/// Initialize Streamglass globals inside an already running GPUI app (after `gpui_kit::init`):
/// preferences, theme, key bindings, app actions, store, bridge subscription and menus.
pub fn init_streamglass(bridge: SharedBridge, cx: &mut App) -> Entity<AppStore> {
    let data_dir = bridge.data_dir();
    let prefs = prefs::load_preferences(&data_dir);
    theme::apply_streamglass_theme(prefs.theme, None, cx);
    actions::bind_keys(cx);
    register_app_actions(cx);

    let mut initial = AppStore::new(prefs, Some(data_dir));
    if initial.prefs.apply_ssl_column_first_run() {
        initial.save_prefs();
    }
    match bridge.snapshot() {
        Ok(snapshot) => initial.apply_snapshot(snapshot),
        Err(error) => initial.connection_error = Some(error.to_string()),
    }
    let store = cx.new(|_| initial);
    cx.set_global(GlobalAppStore(store.clone()));
    cx.set_global(GlobalBridge(bridge.clone()));
    cx.set_global(FocusedMenuRole(MenuWindowRole::Main));

    let (sink, rx) = crate::bridge::ui_event_channel();
    bridge.subscribe(sink);
    spawn_event_pump(rx, store.clone(), cx);

    cx.subscribe(&store, |_, event: &StoreEvent, cx| {
        if matches!(event, StoreEvent::MenuStateChanged) {
            refresh_menus(cx);
        }
    })
    .detach();
    window_manager::install(cx);
    refresh_menus(cx);
    store
}

/// Open the main workbench window, mounting the read-only inspector and overlay host.
pub fn open_main_window(cx: &mut App) -> anyhow::Result<()> {
    let options = window_options(WindowKind::Main, cx);
    let (handle, view) = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| {
            let mut root = WorkbenchRoot::new(window, cx);
            let inspector = cx.new(|cx| InspectorPanel::new(window, cx));
            let overlays = cx.new(|cx| OverlayHost::new(window, cx));
            root.mount_inspector(inspector.into(), cx);
            root.mount_overlay_host(overlays.into(), cx);
            root
        })
    })?;
    window_manager::register_main_window(handle, &view, cx);
    window_manager::drain_routes(cx);
    Ok(())
}

/// Launch the desktop app: bundled assets (`AllAssets`, so icons render), gpui-component
/// init, Streamglass globals over `bridge`, then the main window.
pub fn launch_desktop(bridge: Arc<dyn UiBackendBridge>) {
    gpui_kit::application()
        .with_assets(AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            init_streamglass(bridge, cx);
            if let Err(error) = open_main_window(cx) {
                tracing::error!(%error, "failed to open the Streamglass window");
                cx.quit();
            }
            cx.activate(true);
        });
}
