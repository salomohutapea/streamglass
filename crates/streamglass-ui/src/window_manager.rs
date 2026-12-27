//! Multi-window routing and lifecycle manager for Streamglass.
//!
//! Translates every [`UtilityWindowRoute`] queued on [`AppStore`] into a GPUI window through
//! [`WindowRegistry::decide`] and [`app::window_options`], tracks open handles and weak view
//! references for existing-window navigation, keeps [`app::FocusedMenuRole`] in sync with
//! window activation and teardown, guards closing the live Breakpoints window while traffic is
//! held, and raises the main workbench window when an unsuppressed LAN approval or a new MCP
//! approval request arrives.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::component::button::ButtonVariant;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, Global, Render, WeakEntity, Window,
    WindowId,
};

use crate::app;
use crate::bridge::{Toast, ToastIcon, UtilityWindowRoute};
use crate::editors::{PausedWindow, RuleEditorMode, RuleEditorWindow};
use crate::focus_return;
use crate::inspector::DetachedInspectorWindow;
use crate::menu::MenuWindowRole;
use crate::overlays::security_prompts;
use crate::state::{AppStore, GlobalAppStore, StoreEvent, WindowKey, WindowOpenDecision};
use crate::theme::WindowKind;
use crate::windows::{
    AboutWindow, ConnectDeviceWindow, SettingsWindow, ToolsWindow, WINDOW_LIMIT_MESSAGE,
};

/// Maximum resolved MCP approval IDs remembered to ignore duplicate/stale snapshots.
const MAX_REMEMBERED_APPROVAL_IDS: usize = 256;
/// Delay before verifying whether macOS allowed activation (falling back to a Dock bounce).
const ATTENTION_FALLBACK_DELAY: Duration = Duration::from_millis(150);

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

/// Tracks seen MCP approval request IDs so only genuinely new approval requests activate the app
/// and focus the main window (never re-renders, countdown ticks, resolutions, or already-shown
/// requests).
#[derive(Debug, Default)]
pub struct McpApprovalActivationTracker {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

impl McpApprovalActivationTracker {
    /// Observe pending MCP approvals from `store` and return `true` iff at least one approval has
    /// an ID never seen before.
    pub fn observe(&mut self, store: &AppStore) -> bool {
        self.observe_ids(store.approvals.iter().map(|req| req.id.as_str()))
    }

    /// Observe an iterator of currently pending approval IDs and return `true` iff any ID is new.
    pub fn observe_ids<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) -> bool {
        let current: Vec<&str> = ids.into_iter().collect();
        let mut has_new = false;
        for id in &current {
            if self.seen.insert((*id).to_string()) {
                self.order.push_back((*id).to_string());
                has_new = true;
            }
        }
        if self.order.len() > MAX_REMEMBERED_APPROVAL_IDS {
            let active: HashSet<&str> = current.into_iter().collect();
            let mut remaining = self.order.len();
            let mut kept = VecDeque::with_capacity(self.order.len());
            while let Some(id) = self.order.pop_front() {
                if remaining > MAX_REMEMBERED_APPROVAL_IDS && !active.contains(id.as_str()) {
                    self.seen.remove(&id);
                    remaining -= 1;
                } else {
                    kept.push_back(id);
                }
            }
            self.order = kept;
        }
        has_new
    }
}

/// Why a close guard is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    /// Only this window is closing.
    Window,
    /// The whole app is quitting.
    Quit,
}

type CloseGuard = Rc<dyn Fn(CloseReason, &mut Window, &mut App) -> bool>;

/// Per-window close guards consulted by Cmd+W, red close button, dialog close helpers,
/// `CloseAuxWindow`, and Quit.
#[derive(Default)]
struct CloseGuards {
    guards: HashMap<WindowId, CloseGuard>,
}

impl Global for CloseGuards {}

/// Windows whose unsaved edits the user agreed to drop for the quit in progress. The edits stay
/// in the window until the app really exits, because another window (or a failed proxy
/// restoration) can still cancel the quit.
#[derive(Default)]
struct QuitDiscards(HashSet<WindowId>);

impl Global for QuitDiscards {}

/// Whether settling a prompt raised for `reason` ends the app (closing the last window quits).
#[must_use]
pub fn quits_app(reason: CloseReason, cx: &App) -> bool {
    reason == CloseReason::Quit || cx.windows().len() == 1
}

/// Let `window` pass its close guard for the current quit without touching its unsaved edits.
pub fn approve_quit_discard(window: &Window, cx: &mut App) {
    cx.default_global::<QuitDiscards>()
        .0
        .insert(window.window_handle().window_id());
}

/// Forget every [`approve_quit_discard`]: the quit was cancelled, so edits are protected again.
pub fn cancel_quit(cx: &mut App) {
    cx.default_global::<QuitDiscards>().0.clear();
}

/// Register a close guard for `handle`. Return `true` to allow the close immediately, or `false`
/// to veto it while showing the window's own confirmation prompt.
///
/// A guard may run again for a quit that is later cancelled, so it must not change state when it
/// returns `true`. After the user picks Save or Discard, make the guard pass and call
/// [`resume_close`] with the same reason. For Discard that means dropping the edits when only the
/// window closes, or [`approve_quit_discard`] when [`quits_app`]. On Cancel during a quit, call
/// [`cancel_quit`].
pub fn register_close_guard(
    handle: AnyWindowHandle,
    guard: impl Fn(CloseReason, &mut Window, &mut App) -> bool + 'static,
    cx: &mut App,
) {
    cx.default_global::<CloseGuards>()
        .guards
        .insert(handle.window_id(), Rc::new(guard));
}

/// Remove any close guard registered for `id`.
pub fn unregister_close_guard(id: WindowId, cx: &mut App) {
    if cx.has_global::<CloseGuards>() {
        cx.global_mut::<CloseGuards>().guards.remove(&id);
    }
}

/// Run the registered close guard for `window`, returning `true` when closing may proceed.
pub fn can_close_window(reason: CloseReason, window: &mut Window, cx: &mut App) -> bool {
    if reason == CloseReason::Quit
        && cx
            .try_global::<QuitDiscards>()
            .is_some_and(|d| d.0.contains(&window.window_handle().window_id()))
    {
        return true;
    }
    let guard = cx
        .try_global::<CloseGuards>()
        .and_then(|g| g.guards.get(&window.window_handle().window_id()).cloned());
    match guard {
        Some(guard) => guard(reason, window, cx),
        None => true,
    }
}

/// Run any close guard on `window`; if it allows closing, unregister and remove the window.
/// Closing the last window quits, so proxies are restored first.
pub fn try_close_window(window: &mut Window, cx: &mut App) -> bool {
    if cx.windows().len() == 1 {
        cx.defer(app::request_quit);
        return false;
    }
    if !can_close_window(CloseReason::Window, window, cx) {
        return false;
    }
    unregister_window(window.window_handle(), cx);
    window.remove_window();
    true
}

/// Finish a close that a guard vetoed, once the user has settled its prompt. A window close goes
/// through quit when this is the last window, so proxies are restored first.
///
/// Both paths are deferred: callers are inside an update of the view the guard needs to read.
pub fn resume_close(reason: CloseReason, window: &mut Window, cx: &mut App) {
    if quits_app(reason, cx) {
        cx.defer(app::continue_quit);
    } else {
        crate::components::close_window(window.window_handle(), cx);
    }
}

/// Check every open window's close guard before quitting. Returns `false` (leaving the app open)
/// if any window vetoes close and shows its own prompt.
pub fn check_all_close_guards(cx: &mut App) -> bool {
    let handles: Vec<AnyWindowHandle> = cx.windows();
    let mut allowed = true;
    for handle in handles {
        let has_guard = cx
            .try_global::<CloseGuards>()
            .is_some_and(|g| g.guards.contains_key(&handle.window_id()));
        if !has_guard {
            continue;
        }
        let ok = handle
            .update(cx, |_, window, cx| {
                can_close_window(CloseReason::Quit, window, cx)
            })
            .unwrap_or(true);
        if !ok {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
            allowed = false;
            break;
        }
    }
    allowed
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
    mcp_approvals: McpApprovalActivationTracker,
}

impl Global for WindowManagerState {}

/// Install the store subscription that routes every `UtilityWindowRoute` and raises the main
/// window when an unsuppressed LAN approval or a new MCP approval arrives. Idempotent per GPUI
/// `App`.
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
            let (next_lan, approval_ids): (Option<String>, Vec<String>) = {
                let s = store.read(cx);
                (
                    security_prompts::pending_lan(s).map(|req| req.address.clone()),
                    s.approvals.iter().map(|req| req.id.clone()).collect(),
                )
            };
            let (raise_lan, raise_mcp) = {
                let state = cx.default_global::<WindowManagerState>();
                let lan = state.lan.observe_address(next_lan);
                let mcp = state
                    .mcp_approvals
                    .observe_ids(approval_ids.iter().map(String::as_str));
                (lan, mcp)
            };
            if raise_mcp {
                security_prompts::arm_auto_activation_guard(cx);
                activate_main_window_for_attention(cx);
            } else if raise_lan {
                activate_or_reopen_main_window(cx);
            }
            if approval_ids.is_empty() {
                security_prompts::clear_auto_activation_guard(cx);
            }
        }
        _ => {}
    })
    .detach();
}

/// Register the main workbench window so it participates in menu-role tracking, close cleanup,
/// and approval activation.
pub fn register_main_window<V: Render + 'static>(
    handle: AnyWindowHandle,
    view: &Entity<V>,
    cx: &mut App,
) {
    attach_lifecycle(WindowKey::Main, handle, view, true, cx);
}

/// Raise, unminimize, and activate the main workbench window if it is open.
pub fn activate_main_window(cx: &mut App) {
    let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) else {
        return;
    };
    let Some(handle) = store.read(cx).windows.handle(&WindowKey::Main) else {
        return;
    };
    macos_activation::unminimize_window_titled(WindowKind::Main.spec().title);
    cx.activate(true);
    let _ = handle.update(cx, |_, window, _| window.activate_window());
}

/// Bring Streamglass to the front for a newly arrived MCP approval: unhide/unminimize and focus
/// the main window (reopening it if it was closed), and request user attention (macOS Dock bounce) if activation is not possible.
pub fn activate_main_window_for_attention(cx: &mut App) {
    let handle = cx
        .try_global::<GlobalAppStore>()
        .and_then(|g| g.0.read(cx).windows.handle(&WindowKey::Main));
    macos_activation::unminimize_window_titled(WindowKind::Main.spec().title);
    cx.activate(true);
    if let Some(handle) = handle {
        let _ = handle.update(cx, |_, window, _| {
            window.activate_window();
            if !window.is_window_active() {
                window.request_attention();
            }
        });
    } else {
        if let Err(error) = app::open_main_window(cx) {
            tracing::error!(%error, "failed to reopen main window for approval prompt");
        }
        macos_activation::request_user_attention_if_inactive();
    }
    // AppKit processes `activateIgnoringOtherApps:` and `makeKeyAndOrderFront:` asynchronously.
    // If macOS blocks activation (for example Secure Event Input or another fullscreen Space) and
    // an approval is still waiting, follow up with a critical Dock bounce so the user notices.
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(ATTENTION_FALLBACK_DELAY)
            .await;
        cx.update(|cx| {
            let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) else {
                return;
            };
            if store.read(cx).approvals.is_empty() {
                return;
            }
            let main_active = store
                .read(cx)
                .windows
                .handle(&WindowKey::Main)
                .and_then(|handle| {
                    handle
                        .update(cx, |_, window, _| window.is_window_active())
                        .ok()
                })
                .unwrap_or(false);
            if !main_active {
                macos_activation::request_user_attention_if_inactive();
            }
        });
    })
    .detach();
}

#[cfg(target_os = "macos")]
mod macos_activation {
    use objc2::msg_send;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2_foundation::NSString;

    /// `NSRequestUserAttentionType::CriticalRequest` (`0`): bounces the Dock icon until the user
    /// brings Streamglass forward.
    const NS_CRITICAL_REQUEST: usize = 0;

    /// Unhide Streamglass if hidden and deminiaturize any miniaturized `NSWindow` matching `title`.
    pub(super) fn unminimize_window_titled(title: &str) {
        let Some(app_cls) = AnyClass::get(c"NSApplication") else {
            return;
        };
        let target = NSString::from_str(title);
        // SAFETY: Called on GPUI's main thread; selectors are standard AppKit `NSApplication`,
        // `NSArray`, `NSWindow`, and `NSString` methods.
        unsafe {
            let app: *mut AnyObject = msg_send![app_cls, sharedApplication];
            let Some(app_ref) = app.as_ref() else {
                return;
            };
            let is_hidden: Bool = msg_send![app_ref, isHidden];
            if is_hidden.as_bool() {
                let nil: *const AnyObject = std::ptr::null();
                let _: () = msg_send![app_ref, unhide: nil];
            }
            let windows: *mut AnyObject = msg_send![app_ref, windows];
            let Some(windows_ref) = windows.as_ref() else {
                return;
            };
            let count: usize = msg_send![windows_ref, count];
            for idx in 0..count {
                let win: *mut AnyObject = msg_send![windows_ref, objectAtIndex: idx];
                let Some(win_ref) = win.as_ref() else {
                    continue;
                };
                let is_mini: Bool = msg_send![win_ref, isMiniaturized];
                if !is_mini.as_bool() {
                    continue;
                }
                let win_title: *mut AnyObject = msg_send![win_ref, title];
                let matches = if let Some(title_ref) = win_title.as_ref() {
                    let eq: Bool = msg_send![title_ref, isEqualToString: &*target];
                    eq.as_bool()
                } else {
                    false
                };
                if matches {
                    let nil: *const AnyObject = std::ptr::null();
                    let _: () = msg_send![win_ref, deminiaturize: nil];
                }
            }
        }
    }

    /// Ask macOS to bounce the Dock icon (`NSApp requestUserAttention:`) when the app is inactive.
    pub(super) fn request_user_attention_if_inactive() {
        let Some(app_cls) = AnyClass::get(c"NSApplication") else {
            return;
        };
        // SAFETY: Called on GPUI's main thread; `sharedApplication`, `isActive`, and
        // `requestUserAttention:` are standard AppKit `NSApplication` methods.
        unsafe {
            let app: *mut AnyObject = msg_send![app_cls, sharedApplication];
            let Some(app_ref) = app.as_ref() else {
                return;
            };
            let is_active: Bool = msg_send![app_ref, isActive];
            if !is_active.as_bool() {
                let _: isize = msg_send![app_ref, requestUserAttention: NS_CRITICAL_REQUEST];
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod macos_activation {
    pub(super) fn unminimize_window_titled(_title: &str) {}
    pub(super) fn request_user_attention_if_inactive() {}
}

/// Raise and activate the main workbench window, reopening it if the user had closed it.
pub fn activate_or_reopen_main_window(cx: &mut App) {
    let has_main = cx
        .try_global::<GlobalAppStore>()
        .is_some_and(|g| g.0.read(cx).windows.handle(&WindowKey::Main).is_some());
    if has_main {
        activate_main_window(cx);
        return;
    }
    cx.activate(true);
    if let Err(error) = app::open_main_window(cx) {
        tracing::error!(%error, "failed to reopen main window for approval prompt");
    }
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
        focus_return::remember(cx);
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
                s.push_toast(
                    Toast::new(WINDOW_LIMIT_MESSAGE).with_icon(ToastIcon::Warning),
                    None,
                );
                cx.notify();
            });
        }
        WindowOpenDecision::Ignore => {}
    }
}

/// Close the currently active window (Cmd+W), honoring any registered close guard.
pub fn close_active_window(cx: &mut App) {
    let Some(handle) = cx.active_window() else {
        return;
    };
    if cx.windows().len() == 1 {
        app::request_quit(cx);
        return;
    }
    let _ = handle.update(cx, |_, window, cx| {
        try_close_window(window, cx);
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
            // Quitting releases held traffic, so only closing the window asks.
            register_close_guard(
                handle,
                |reason, window, cx| reason == CloseReason::Quit || try_close_paused(window, cx),
                cx,
            );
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
            crate::components::motion::track_window_activity(window, cx);
            cx.observe_window_activation(window, move |_, window, cx| {
                if window.is_window_active() {
                    app::set_focused_menu_role(role, cx);
                } else if cx.active_window().is_none() {
                    app::set_focused_menu_role(MenuWindowRole::None, cx);
                }
                focus_return::note_activation_change(cx);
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
            if !can_close_window(CloseReason::Window, window, cx) {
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
        return true;
    }
    let can_close = match (view, cx.try_global::<GlobalAppStore>()) {
        (Some(view), Some(store)) => view.read(cx).can_close_without_prompt(store.0.read(cx)),
        _ => true,
    };
    if can_close {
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
    let window_id = handle.window_id();
    crate::components::glass::unregister_window(window_id, cx);
    crate::components::motion::untrack_window_activity(window_id, cx);
    unregister_close_guard(window_id, cx);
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
        if key == WindowKey::Paused {
            focus_return::paused_window_closing(cx.active_window() == Some(handle), cx);
        }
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

    fn approval(id: &str) -> crate::bridge::ApprovalRequest {
        crate::bridge::ApprovalRequest {
            id: id.into(),
            kind: crate::bridge::ApprovalKind::Send,
            title: format!("Replay to api.example.com ({id})"),
            details: vec![("URL".into(), "https://api.example.com/v1".into())],
            source: None,
            expires_at_ms: 120_000,
        }
    }

    #[test]
    fn mcp_approval_activation_triggers_only_on_new_approval_ids() {
        let mut tracker = McpApprovalActivationTracker::default();
        let mut store = AppStore::default();

        // Empty list never activates.
        assert!(!tracker.observe(&store));

        // First new approval arrives -> activates once.
        store.approvals = vec![approval("ap-1")];
        assert!(tracker.observe(&store));

        // Re-renders, countdown ticks, and unrelated store updates with same ID do not re-activate.
        assert!(!tracker.observe(&store));
        assert!(!tracker.observe(&store));

        // Second brand-new approval arrives while the first is still pending -> activates once.
        store.approvals.push(approval("ap-2"));
        assert!(tracker.observe(&store));
        assert!(!tracker.observe(&store));

        // First approval resolves and ap-2 becomes frontmost -> already seen, does not re-activate.
        store.approvals.remove(0);
        assert!(!tracker.observe(&store));

        // Queue empties -> does not activate.
        store.approvals.clear();
        assert!(!tracker.observe(&store));

        // Stale re-delivery of an already-seen ID does not re-activate.
        store.approvals = vec![approval("ap-1")];
        assert!(!tracker.observe(&store));

        // A genuinely new approval ID activates again.
        store.approvals = vec![approval("ap-3")];
        assert!(tracker.observe(&store));
        assert!(!tracker.observe(&store));
    }

    #[test]
    fn mcp_approval_tracker_bounds_memory_while_keeping_active_ids() {
        let mut tracker = McpApprovalActivationTracker::default();
        assert!(tracker.observe_ids(["active-0"]));
        for i in 1..=300 {
            let id = format!("ap-{i}");
            assert!(tracker.observe_ids(["active-0", id.as_str()]));
        }
        // Still remembers active-0 and does not exceed the cap while pruning resolved IDs.
        assert!(!tracker.observe_ids(["active-0"]));
        assert!(tracker.seen.len() <= MAX_REMEMBERED_APPROVAL_IDS);
    }
}
