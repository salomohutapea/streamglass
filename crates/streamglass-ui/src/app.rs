//! Desktop application launcher, globals, action routing, and foreground event pump.

use std::sync::Arc;
use std::time::Duration;

use crate::zoom::{fixed_px, px};
use gpui_kit::assets::AllAssets;
use gpui_kit::{
    Action, App, AppContext as _, Bounds, Entity, Global, PromptLevel, TitlebarOptions, Window,
    WindowBounds, WindowOptions, point, size,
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
    SettingsSection, SetupPage, SharedBridge, ToolId, UiBackendBridge, UiEvent, UiEventReceiver,
    UtilityWindowRoute,
};
use crate::inspector::InspectorPanel;
use crate::menu::{self, MenuState, MenuWindowRole};
use crate::overlays::OverlayHost;
use crate::prefs::{self, SavedWindowBounds, ZoomChange};
use crate::state::{AppStore, GlobalAppStore, StoreEvent};
use crate::theme::{self, ThemeMode, WindowKind};
use crate::window_manager;
use crate::workbench::WorkbenchRoot;

/// Coalescing window of the foreground event pump (one frame at 60 Hz). The pump sleeps until the
/// engine sends something, then waits this long so a burst becomes a single store update; it
/// never wakes on a timer while the engine is quiet.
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
    if quit_in_progress(cx) {
        return;
    }
    window_manager::cancel_quit(cx);
    continue_quit(cx);
}

fn quit_in_progress(cx: &App) -> bool {
    cx.try_global::<QuitInProgress>()
        .is_some_and(|state| state.0)
}

/// Carry on with a quit after a window settled its unsaved-changes prompt, keeping the answers
/// other windows already gave.
pub fn continue_quit(cx: &mut App) {
    if quit_in_progress(cx) {
        return;
    }
    if !window_manager::check_all_close_guards(cx) {
        return;
    }
    cx.set_global(QuitInProgress(true));
    // Persist window geometry that is still waiting on the debounce timer.
    flush_window_bounds(cx);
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
            let advice = if targets.iter().any(|target| target.starts_with("mac:")) {
                "Your Mac may have no internet after Streamglass quits. To fix it, open System Settings › Network, choose your network, then Details › Proxies, and turn off Web proxy and Secure web proxy."
            } else {
                "Your proxy settings may still point to Streamglass. Keep the app open and restore them in Connect a device or system settings."
            };
            let detail = format!("{advice}\n{}", errors.join("\n"));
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
            let _ = cx.update(|cx| {
                window_manager::cancel_quit(cx);
                cx.set_global(QuitInProgress(false));
            });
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

/// Window options for a Streamglass window kind: the remembered size and position (clamped onto
/// a connected display) or the spec size centered, min size, hidden-inset transparent titlebar
/// with the Electron traffic-light position.
#[must_use]
pub fn window_options(kind: WindowKind, cx: &App) -> WindowOptions {
    let spec = kind.spec();
    let window_bounds = restored_window_bounds(kind, cx).unwrap_or_else(|| {
        WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(spec.width), px(spec.height)),
            cx,
        ))
    });
    WindowOptions {
        window_bounds: Some(window_bounds),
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

/// Window kinds whose size and position are remembered between launches. Detached inspectors
/// open one per record (restoring a single frame would stack them exactly on top of each other)
/// and About is a fixed-size card.
#[must_use]
pub fn remembers_geometry(kind: WindowKind) -> bool {
    !matches!(kind, WindowKind::DetachedInspector | WindowKind::About)
}

/// Saved geometry for `kind`, clamped into a connected display's visible area. Falls back to the
/// saved size centered on the primary display when the original screen is gone.
fn restored_window_bounds(kind: WindowKind, cx: &App) -> Option<WindowBounds> {
    if !remembers_geometry(kind) {
        return None;
    }
    let store = cx.try_global::<GlobalAppStore>()?.0.clone();
    let saved = store.read(cx).prefs.window_bounds_for(kind)?.clone();
    let spec = kind.spec();
    let displays = cx.displays();
    let center = point(
        fixed_px(saved.x + saved.width / 2.0),
        fixed_px(saved.y + saved.height / 2.0),
    );
    let by_uuid = saved.display_uuid.as_deref().and_then(|uuid| {
        displays
            .iter()
            .find(|d| d.uuid().is_ok_and(|id| id.to_string() == uuid))
    });
    let matched = by_uuid.or_else(|| displays.iter().find(|d| d.bounds().contains(&center)));
    let display = matched.cloned().or_else(|| cx.primary_display())?;
    let visible = display.visible_bounds();
    let (min_w, min_h) = spec.min_size.unwrap_or((480.0, 320.0));
    let (mut x, mut y, width, height) = saved.clamp_to_visible(
        f32::from(visible.origin.x),
        f32::from(visible.origin.y),
        f32::from(visible.size.width),
        f32::from(visible.size.height),
        f32::from(px(min_w)),
        f32::from(px(min_h)),
        spec.resizable,
        f32::from(px(spec.width)),
        f32::from(px(spec.height)),
    );
    if matched.is_none() {
        // The saved origin belongs to a screen that is no longer connected.
        x = f32::from(visible.origin.x) + (f32::from(visible.size.width) - width) / 2.0;
        y = f32::from(visible.origin.y) + (f32::from(visible.size.height) - height) / 2.0;
    }
    let bounds = Bounds::new(
        point(fixed_px(x), fixed_px(y)),
        size(fixed_px(width), fixed_px(height)),
    );
    Some(if saved.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    })
}

/// Pending debounced write of window geometry to the preferences file.
#[derive(Default)]
struct WindowBoundsSave {
    scheduled: bool,
}

impl Global for WindowBoundsSave {}

/// Remember `window`'s current frame for `kind` (called from the window-bounds observer).
/// Updates preferences in memory immediately and writes them to disk after a short debounce.
pub fn record_window_bounds(kind: WindowKind, window: &Window, cx: &mut App) {
    if !remembers_geometry(kind) || window.is_fullscreen() {
        return;
    }
    let (bounds, maximized) = match window.window_bounds() {
        WindowBounds::Windowed(bounds) => (bounds, false),
        WindowBounds::Maximized(bounds) => (bounds, true),
        WindowBounds::Fullscreen(_) => return,
    };
    let saved = SavedWindowBounds {
        x: f32::from(bounds.origin.x),
        y: f32::from(bounds.origin.y),
        width: f32::from(bounds.size.width),
        height: f32::from(bounds.size.height),
        display_uuid: window
            .display(cx)
            .and_then(|display| display.uuid().ok())
            .map(|uuid| uuid.to_string()),
        maximized,
    };
    let changed = store(cx).update(cx, |store, _| store.prefs.set_window_bounds(kind, saved));
    if changed {
        schedule_window_bounds_flush(cx);
    }
}

fn schedule_window_bounds_flush(cx: &mut App) {
    let state = cx.default_global::<WindowBoundsSave>();
    if state.scheduled {
        return;
    }
    state.scheduled = true;
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(600))
            .await;
        cx.update(flush_window_bounds);
    })
    .detach();
}

/// Write any remembered window geometry to disk now.
pub fn flush_window_bounds(cx: &mut App) {
    cx.default_global::<WindowBoundsSave>().scheduled = false;
    if cx.try_global::<GlobalAppStore>().is_none() {
        return;
    }
    store(cx).update(cx, |store, _| {
        store.save_prefs();
    });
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
    crate::components::glass::sync_appearance_all_windows(mode, cx);
    let store = store(cx);
    store.update(cx, |store, cx| {
        store.set_theme(mode);
        cx.emit(StoreEvent::MenuStateChanged);
        cx.notify();
    });
    cx.refresh_windows();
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

    cx.on_action(|_: &ZoomIn, cx| crate::zoom::change(ZoomChange::In, cx));
    cx.on_action(|_: &ZoomOut, cx| crate::zoom::change(ZoomChange::Out, cx));
    cx.on_action(|_: &ZoomReset, cx| crate::zoom::change(ZoomChange::Reset, cx));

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

/// Wake-driven event pump: sleep until the engine sends an event, coalesce for one frame
/// ([`EVENT_PUMP_INTERVAL`]), then drain and fold the whole batch into the store with at most one
/// notification per batch. Idle cost is zero wakeups.
fn spawn_event_pump(rx: UiEventReceiver, store: Entity<AppStore>, cx: &mut App) {
    cx.spawn(async move |cx| {
        loop {
            rx.wait().await;
            // Let a burst of pushes land so they coalesce into one update per frame.
            cx.background_executor().timer(EVENT_PUMP_INTERVAL).await;
            let Some(events) = rx.try_drain() else {
                break;
            };
            if events.is_empty() {
                if rx.senders_gone() {
                    break;
                }
                continue;
            }
            cx.update(|cx| {
                store.update(cx, |store, cx| {
                    let emitted = fold_events(store, events);
                    if emitted.is_empty() {
                        return;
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

/// Apply a drained batch to the store, returning the de-duplicated store events to emit. An empty
/// result means nothing observable changed, so no view needs to wake.
pub(crate) fn fold_events(store: &mut AppStore, events: Vec<UiEvent>) -> Vec<StoreEvent> {
    let mut emitted = Vec::new();
    for event in events {
        for store_event in store.apply_event(event) {
            if !emitted.contains(&store_event) {
                emitted.push(store_event);
            }
        }
    }
    emitted
}

/// Initialize Streamglass globals inside an already running GPUI app (after `gpui_kit::init`):
/// preferences, theme, key bindings, app actions, store, bridge subscription and menus.
pub fn init_streamglass(bridge: SharedBridge, cx: &mut App) -> Entity<AppStore> {
    let data_dir = bridge.data_dir();
    let prefs = prefs::load_preferences(&data_dir);
    crate::zoom::set_factor(prefs.ui_zoom_factor());
    theme::apply_streamglass_theme(prefs.theme, None, cx);
    actions::bind_keys(cx);
    register_app_actions(cx);

    let mut initial = AppStore::new(prefs, Some(data_dir));
    let ssl_added = initial.prefs.apply_ssl_column_first_run();
    let id_added = initial.prefs.apply_id_column_first_run();
    if ssl_added || id_added {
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
        crate::zoom::apply(window);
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
            // Quitting from the Dock, AppleScript, logging out or restarting never reaches
            // `request_quit`, and on macOS the process exits without returning from `run`, so the
            // Mac's proxy settings and stored captures are cleaned up here. The work runs in the
            // closure itself because GPUI waits only briefly for the returned future.
            let quitting = bridge.clone();
            cx.on_app_quit(move |cx| {
                flush_window_bounds(cx);
                quitting.shutdown();
                async {}
            })
            .detach();
            init_streamglass(bridge, cx);
            if let Err(error) = open_main_window(cx) {
                tracing::error!(%error, "failed to open the Streamglass window");
                cx.quit();
            }
            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{EngineSnapshot, shared_rows, synthetic_row};

    fn store_with_rows() -> AppStore {
        let mut store = AppStore::default();
        store.apply_snapshot(EngineSnapshot {
            records: shared_rows([synthetic_row("a", "GET", "https://a.test/", 1.0)]),
            ..EngineSnapshot::default()
        });
        store
    }

    #[test]
    fn a_burst_of_noop_events_emits_nothing() {
        let mut store = store_with_rows();
        let same = store.snapshot.clone();
        let events = vec![
            UiEvent::RecordUpdated {
                record_id: "a".into(),
                revision: 3,
            },
            UiEvent::SseEventsAppended {
                record_id: "a".into(),
                event_count: 2,
            },
            UiEvent::StateUpdated(Box::new(same)),
        ];
        assert!(fold_events(&mut store, events).is_empty());
    }

    #[test]
    fn a_batch_emits_each_store_event_once() {
        let mut store = store_with_rows();
        let mut changed = store.snapshot.clone();
        {
            let row = Arc::make_mut(&mut Arc::make_mut(&mut changed.records)[0]);
            row.status_code = Some(500);
            row.rev += 1;
        }
        let mut changed_again = changed.clone();
        Arc::make_mut(&mut Arc::make_mut(&mut changed_again.records)[0]).rev += 1;
        let emitted = fold_events(
            &mut store,
            vec![
                UiEvent::StateUpdated(Box::new(changed)),
                UiEvent::StateUpdated(Box::new(changed_again)),
                UiEvent::ConnectionRestored,
            ],
        );
        assert_eq!(
            emitted
                .iter()
                .filter(|e| **e == StoreEvent::Changed)
                .count(),
            1
        );
        assert_eq!(
            emitted
                .iter()
                .filter(|e| **e == StoreEvent::MenuStateChanged)
                .count(),
            1
        );
    }
}
