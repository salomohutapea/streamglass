//! Native macOS application menu, ported from `electron/menu.mjs`.
//!
//! [`MenuState`] mirrors `validateMenuState` (11 flags + theme/kind/tab); [`build_native_menus`]
//! reproduces the template order, labels and `sync()` enabled/checked rules. Rebuild and
//! re-install the bar with [`install_native_menus`] whenever the focused window's state changes.
//! Electron's `role:` items map to Streamglass actions (`Quit`, `Hide`, ...) or GPUI `OsAction`s.

use gpui_kit::component::input::{
    Copy as InputCopy, Cut as InputCut, Paste as InputPaste, Redo as InputRedo,
    SelectAll as InputSelectAll, Undo as InputUndo,
};
use gpui_kit::{Action, App, Menu, MenuItem, OsAction, SystemMenuType};

use crate::actions::{
    BringAllToFront, ClearCaptures, ClearDeviceCaptures, CloseWindow, CopyAsCurl, DeleteSelected,
    DetachInspector, ExportAll, ExportCurl, ExportRequest, ExportResponse, ExportSseEvents,
    FocusSearch, FocusSidebarFilter, Hide, HideOthers, InspectConsole, InspectEvents,
    InspectNextTab, InspectOverview, InspectPrevTab, InspectRequest, InspectResponse,
    InspectorPositionBelow, InspectorPositionRight, Minimize, NewBreakpointFromSelection,
    NewScriptFromSelection, OpenAbout, OpenAgentSettings, OpenAssertions, OpenBlock,
    OpenBreakpoints, OpenCodecs, OpenCommandPalette, OpenCompare, OpenConnectDevice,
    OpenCreateMock, OpenCustomFields, OpenJourneys, OpenMapLocal, OpenMapRemote,
    OpenNetworkConditioner, OpenNotes, OpenPausedBreakpoints, OpenRepeat, OpenReplay, OpenRewrite,
    OpenSavedFilters, OpenSavedSessions, OpenScenarios, OpenScripts, OpenSettings, OpenShare,
    OpenShortcutSheet, OpenWorkspaces, Quit, SetupAndroidDevice, SetupAndroidEmulator,
    SetupIosDevice, SetupIosSimulator, SetupThisMac, ShowAll, ShowWalkthrough, ShowWelcomeTour,
    ThemeDark, ThemeLight, ToggleCapture, ToggleFullScreen, ToggleInspector, ToggleProxy,
    ToggleSidebar, ViewAllRequests, ViewPinnedRequests, ViewSseRequests, WindowZoom, ZoomIn,
    ZoomOut, ZoomReset,
};
use crate::state::{self, AppStore, InspectorTab, Library};
use crate::theme::ThemeMode;

/// Which kind of window has focus (`register(win, detached, editor, tools)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MenuWindowRole {
    /// No Streamglass window focused: everything stateful is disabled.
    #[default]
    None,
    Main,
    /// Detached inspector: library/layout items disabled.
    Detached,
    /// Breakpoints/Scripts/Paused/About windows: no capability state.
    Editor,
    /// The Tools window forwards non-tool commands to its owner, so it reports the owner state.
    Tools,
}

/// Capability state of the focused window (traffic and credentials never enter the menu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuState {
    pub role: MenuWindowRole,
    pub ready: bool,
    pub busy: bool,
    pub modal: bool,
    pub selected: bool,
    pub inspectable: bool,
    pub has_response: bool,
    pub has_events: bool,
    pub has_records: bool,
    pub has_device_records: bool,
    pub capture_paused: bool,
    pub proxy_running: bool,
    pub theme: ThemeMode,
    /// Only `all`/`sse` exist in the menu enum; Pinned reports `all`.
    pub sse_view: bool,
    pub tab: InspectorTab,
}

impl Default for MenuState {
    fn default() -> Self {
        Self {
            role: MenuWindowRole::None,
            ready: false,
            busy: false,
            modal: false,
            selected: false,
            inspectable: false,
            has_response: false,
            has_events: false,
            has_records: false,
            has_device_records: false,
            capture_paused: false,
            proxy_running: true,
            theme: ThemeMode::Dark,
            sse_view: false,
            tab: InspectorTab::Overview,
        }
    }
}

impl MenuState {
    /// `App.tsx:508` `menuState` for a window showing `store`.
    #[must_use]
    pub fn from_store(store: &AppStore, role: MenuWindowRole) -> Self {
        let selected_row = store.selected_row();
        let detail = store.selected_capture_detail();
        let inspectable =
            selected_row.is_some_and(|r| r.kind != "tunnel" && r.is_encrypted != Some(true));
        let device_filter = store.filters.device.as_deref();
        Self {
            role,
            ready: store.connected && store.connection_error.is_none(),
            busy: store.busy,
            modal: store.overlay.is_modal(),
            selected: selected_row.is_some(),
            inspectable,
            has_response: detail.is_some_and(|d| d.response.is_some())
                || selected_row.is_some_and(|r| r.status_code.is_some()),
            has_events: selected_row.is_some_and(state::is_sse),
            has_records: !store.snapshot.records.is_empty(),
            has_device_records: device_filter.is_some_and(|d| store.has_device_records(d)),
            capture_paused: store.snapshot.settings.settings.capture_paused,
            proxy_running: store.snapshot.settings.proxy_running,
            theme: store.prefs.theme,
            sse_view: store.filters.library == Library::Sse,
            tab: store.inspector_tab,
        }
    }

    fn has_state(&self) -> bool {
        matches!(
            self.role,
            MenuWindowRole::Main | MenuWindowRole::Detached | MenuWindowRole::Tools
        )
    }

    /// `active = !!state && !state.modal`
    #[must_use]
    pub fn active(&self) -> bool {
        self.has_state() && !self.modal
    }

    /// `ready = active && state.ready && !state.busy`
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.active() && self.ready && !self.busy
    }

    /// Whether a row is selected and the window is ready.
    #[must_use]
    pub fn is_selected(&self) -> bool {
        self.is_ready() && self.selected
    }

    /// Whether the selected row has inspectable HTTP/SSE content.
    #[must_use]
    pub fn is_inspectable(&self) -> bool {
        self.is_selected() && self.inspectable
    }

    /// `library = active && !detached`
    #[must_use]
    pub fn library(&self) -> bool {
        self.active() && self.role != MenuWindowRole::Detached
    }

    /// Dynamic capture toggle label.
    #[must_use]
    pub fn capture_label(&self) -> &'static str {
        if self.has_state() && !self.proxy_running {
            "Start Capture and Rules"
        } else if self.has_state() && self.capture_paused {
            "Resume Capture and Rules"
        } else {
            "Pause Capture and Rules"
        }
    }

    /// Dynamic proxy listener toggle label.
    #[must_use]
    pub fn proxy_label(&self) -> &'static str {
        if self.has_state() && !self.proxy_running {
            "Start Proxy"
        } else {
            "Stop Proxy"
        }
    }
}

fn item(name: &'static str, action: impl Action, enabled: bool) -> MenuItem {
    MenuItem::action(name, action).disabled(!enabled)
}

fn check(name: &'static str, action: impl Action, enabled: bool, checked: bool) -> MenuItem {
    MenuItem::action(name, action)
        .disabled(!enabled)
        .checked(checked)
}

/// Build the full menu bar for `state`, in `menu.mjs` template order.
#[must_use]
pub fn build_native_menus(state: &MenuState) -> Vec<Menu> {
    let ready = state.is_ready();
    let selected = state.is_selected();
    let inspectable = state.is_inspectable();
    let library = state.library();
    let active = state.active();
    let tab = |t: InspectorTab| state.has_state() && state.tab == t;
    let tab_enabled = |t: InspectorTab| {
        if t == InspectorTab::Overview {
            selected
        } else {
            inspectable
        }
    };

    vec![
        Menu::new("Streamglass").items([
            MenuItem::action("About Streamglass", OpenAbout),
            MenuItem::separator(),
            item("Settings…", OpenSettings, ready),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Streamglass", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Streamglass", Quit),
        ]),
        Menu::new("File").items([
            item("Connect Device…", OpenConnectDevice, ready),
            MenuItem::separator(),
            item("Saved Capture Sessions", OpenSavedSessions, ready),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new("Export Selected").items([
                item("cURL…", ExportCurl, inspectable),
                item("Request…", ExportRequest, inspectable),
                item(
                    "Response…",
                    ExportResponse,
                    inspectable && state.has_response,
                ),
                item(
                    "SSE Events…",
                    ExportSseEvents,
                    inspectable && state.has_events,
                ),
            ])),
            item(
                "Export All Captures…",
                ExportAll,
                ready && state.has_records,
            ),
            MenuItem::separator(),
            MenuItem::action("Close Window", CloseWindow),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", InputUndo, OsAction::Undo),
            MenuItem::os_action("Redo", InputRedo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", InputCut, OsAction::Cut),
            MenuItem::os_action("Copy", InputCopy, OsAction::Copy),
            item("Copy as cURL", CopyAsCurl, inspectable),
            MenuItem::os_action("Paste", InputPaste, OsAction::Paste),
            MenuItem::os_action("Select All", InputSelectAll, OsAction::SelectAll),
        ]),
        Menu::new("Capture").items([
            item(state.capture_label(), ToggleCapture, ready),
            item(state.proxy_label(), ToggleProxy, ready),
            MenuItem::separator(),
            item("Delete Selected Request", DeleteSelected, selected),
            item(
                "Clear Selected Device’s Requests…",
                ClearDeviceCaptures,
                ready && library && state.has_device_records,
            ),
            item(
                "Clear All Requests…",
                ClearCaptures,
                ready && state.has_records,
            ),
        ]),
        Menu::new("Inspect").items([
            check(
                "Overview",
                InspectOverview,
                tab_enabled(InspectorTab::Overview),
                tab(InspectorTab::Overview),
            ),
            check(
                "Request",
                InspectRequest,
                tab_enabled(InspectorTab::Request),
                tab(InspectorTab::Request),
            ),
            check(
                "Response",
                InspectResponse,
                tab_enabled(InspectorTab::Response),
                tab(InspectorTab::Response),
            ),
            check(
                "SSE Events",
                InspectEvents,
                tab_enabled(InspectorTab::Events),
                tab(InspectorTab::Events),
            ),
            check(
                "Script Console",
                InspectConsole,
                tab_enabled(InspectorTab::Console),
                tab(InspectorTab::Console),
            ),
            MenuItem::separator(),
            item("Previous Tab", InspectPrevTab, selected),
            item("Next Tab", InspectNextTab, selected),
            MenuItem::separator(),
            item(
                "Detach Inspector",
                DetachInspector,
                selected && state.role != MenuWindowRole::Detached,
            ),
        ]),
        Menu::new("Rules").items([
            item("Breakpoint Rules", OpenBreakpoints, ready),
            item(
                "New Breakpoint from Selected Request…",
                NewBreakpointFromSelection,
                inspectable,
            ),
            item("Paused Breakpoints", OpenPausedBreakpoints, ready),
            MenuItem::separator(),
            item("JavaScript Rules", OpenScripts, ready),
            item(
                "New JavaScript Rule from Selected Request…",
                NewScriptFromSelection,
                inspectable,
            ),
        ]),
        Menu::new("Tools").items([
            item("Map Local", OpenMapLocal, ready),
            item("Map Remote", OpenMapRemote, ready),
            item("Rewrite", OpenRewrite, ready),
            item("Block", OpenBlock, ready),
            item("Network Conditioner", OpenNetworkConditioner, ready),
            MenuItem::separator(),
            item("Search Journeys", OpenJourneys, ready),
            item("Custom Fields", OpenCustomFields, ready),
            item("Capture Assertions", OpenAssertions, ready),
            item("Repeated Replay", OpenRepeat, ready),
            item("Saved Filters", OpenSavedFilters, ready),
            item("Notes and Highlights", OpenNotes, ready),
            MenuItem::separator(),
            item("Compare Captures…", OpenCompare, ready && state.has_records),
            item("Edit and Resend…", OpenReplay, ready),
            item("Test Scenarios", OpenScenarios, ready),
            item(
                "Save Capture as Mock…",
                OpenCreateMock,
                inspectable && state.has_response,
            ),
            item("Redacted Export…", OpenShare, inspectable),
            MenuItem::separator(),
            item("Configuration Workspaces", OpenWorkspaces, ready),
            item("Body Codecs", OpenCodecs, ready),
            item("Agent (MCP) Setup…", OpenAgentSettings, ready),
        ]),
        Menu::new("Certificate / Setup").items([
            item("This Mac…", SetupThisMac, ready),
            item("iOS Simulator…", SetupIosSimulator, ready),
            item("iOS Device…", SetupIosDevice, ready),
            item("Android Emulator…", SetupAndroidEmulator, ready),
            item("Android Device…", SetupAndroidDevice, ready),
        ]),
        Menu::new("View").items([
            item("Toggle Sidebar", ToggleSidebar, library),
            item("Toggle Inspector", ToggleInspector, ready && library),
            item(
                "Inspector on Right",
                InspectorPositionRight,
                ready && library,
            ),
            item("Inspector Below", InspectorPositionBelow, ready && library),
            MenuItem::separator(),
            check(
                "All Requests",
                ViewAllRequests,
                library,
                state.has_state() && !state.sse_view,
            ),
            check(
                "SSE Requests",
                ViewSseRequests,
                library,
                state.has_state() && state.sse_view,
            ),
            item("Pinned Requests", ViewPinnedRequests, library),
            MenuItem::separator(),
            item("Find in Captured Traffic…", FocusSearch, library),
            item("Filter Sidebar…", FocusSidebarFilter, library),
            item("Command Palette…", OpenCommandPalette, ready),
            MenuItem::separator(),
            check(
                "Light Appearance",
                ThemeLight,
                active,
                state.has_state() && state.theme == ThemeMode::Light,
            ),
            check(
                "Dark Appearance",
                ThemeDark,
                active,
                state.has_state() && state.theme == ThemeMode::Dark,
            ),
            MenuItem::separator(),
            MenuItem::action("Zoom In", ZoomIn),
            MenuItem::action("Zoom Out", ZoomOut),
            MenuItem::action("Actual Size", ZoomReset),
            MenuItem::separator(),
            MenuItem::action("Toggle Full Screen", ToggleFullScreen),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", WindowZoom),
            MenuItem::separator(),
            MenuItem::action("Bring All to Front", BringAllToFront),
        ]),
        Menu::new("Help").items([
            item("Keyboard Shortcuts", OpenShortcutSheet, ready),
            MenuItem::separator(),
            item("Welcome Tour", ShowWelcomeTour, ready),
            item("Interactive Walkthrough", ShowWalkthrough, ready),
        ]),
    ]
}

/// Install (or refresh) the macOS menu bar.
pub fn install_native_menus(state: &MenuState, cx: &App) {
    cx.set_menus(build_native_menus(state));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ActiveOverlay;

    fn find<'a>(menus: &'a [Menu], action_name: &str) -> Option<&'a MenuItem> {
        fn walk<'a>(items: &'a [MenuItem], name: &str) -> Option<&'a MenuItem> {
            items.iter().find_map(|item| match item {
                MenuItem::Action { action, .. } if action.name() == name => Some(item),
                MenuItem::Submenu(menu) => walk(&menu.items, name),
                _ => None,
            })
        }
        menus.iter().find_map(|m| walk(&m.items, action_name))
    }

    fn label(item: &MenuItem) -> String {
        match item {
            MenuItem::Action { name, .. } => name.to_string(),
            _ => String::new(),
        }
    }

    fn ready_main() -> MenuState {
        MenuState {
            role: MenuWindowRole::Main,
            ready: true,
            has_records: true,
            ..MenuState::default()
        }
    }

    #[test]
    fn menu_bar_order_matches_electron_template() {
        let menus = build_native_menus(&MenuState::default());
        let names: Vec<String> = menus.iter().map(|m| m.name.to_string()).collect();
        assert_eq!(
            names,
            [
                "Streamglass",
                "File",
                "Edit",
                "Capture",
                "Inspect",
                "Rules",
                "Tools",
                "Certificate / Setup",
                "View",
                "Window",
                "Help"
            ]
        );
    }

    #[test]
    fn nothing_stateful_is_enabled_without_a_window() {
        let menus = build_native_menus(&MenuState::default());
        for name in [
            "streamglass::OpenSettings",
            "streamglass::ToggleCapture",
            "streamglass::ExportAll",
            "streamglass::ThemeDark",
        ] {
            assert!(find(&menus, name).unwrap().is_disabled(), "{name}");
        }
        assert!(
            !find(&menus, "streamglass::OpenAbout")
                .unwrap()
                .is_disabled()
        );
        assert!(!find(&menus, "streamglass::ZoomIn").unwrap().is_disabled());
    }

    #[test]
    fn ready_main_window_rules() {
        let state = ready_main();
        let menus = build_native_menus(&state);
        assert!(
            !find(&menus, "streamglass::OpenSettings")
                .unwrap()
                .is_disabled()
        );
        assert!(
            !find(&menus, "streamglass::ExportAll")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&menus, "streamglass::ExportCurl")
                .unwrap()
                .is_disabled(),
            "needs a selection"
        );
        assert!(
            find(&menus, "streamglass::DeleteSelected")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&menus, "streamglass::ClearDeviceCaptures")
                .unwrap()
                .is_disabled()
        );
        assert!(find(&menus, "streamglass::ThemeDark").unwrap().is_checked());
        assert!(
            find(&menus, "streamglass::ViewAllRequests")
                .unwrap()
                .is_checked()
        );
        assert_eq!(
            label(find(&menus, "streamglass::ToggleCapture").unwrap()),
            "Pause Capture and Rules"
        );
        assert_eq!(
            label(find(&menus, "streamglass::ToggleProxy").unwrap()),
            "Stop Proxy"
        );
    }

    #[test]
    fn selection_and_dynamic_labels() {
        let state = MenuState {
            selected: true,
            inspectable: true,
            has_response: true,
            has_events: false,
            capture_paused: true,
            tab: InspectorTab::Response,
            sse_view: true,
            theme: ThemeMode::Light,
            ..ready_main()
        };
        let menus = build_native_menus(&state);
        assert!(
            !find(&menus, "streamglass::ExportResponse")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&menus, "streamglass::ExportSseEvents")
                .unwrap()
                .is_disabled()
        );
        assert!(
            !find(&menus, "streamglass::OpenCreateMock")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&menus, "streamglass::InspectResponse")
                .unwrap()
                .is_checked()
        );
        assert!(
            !find(&menus, "streamglass::InspectOverview")
                .unwrap()
                .is_checked()
        );
        assert!(
            find(&menus, "streamglass::ViewSseRequests")
                .unwrap()
                .is_checked()
        );
        assert!(
            find(&menus, "streamglass::ThemeLight")
                .unwrap()
                .is_checked()
        );
        assert_eq!(
            label(find(&menus, "streamglass::ToggleCapture").unwrap()),
            "Resume Capture and Rules"
        );
        let stopped = MenuState {
            proxy_running: false,
            ..state
        };
        let menus = build_native_menus(&stopped);
        assert_eq!(
            label(find(&menus, "streamglass::ToggleCapture").unwrap()),
            "Start Capture and Rules"
        );
        assert_eq!(
            label(find(&menus, "streamglass::ToggleProxy").unwrap()),
            "Start Proxy"
        );
    }

    #[test]
    fn modal_busy_and_detached_rules() {
        let modal = MenuState {
            modal: true,
            ..ready_main()
        };
        assert!(
            find(&build_native_menus(&modal), "streamglass::ThemeDark")
                .unwrap()
                .is_disabled()
        );
        let busy = MenuState {
            busy: true,
            ..ready_main()
        };
        let menus = build_native_menus(&busy);
        assert!(
            find(&menus, "streamglass::OpenSettings")
                .unwrap()
                .is_disabled()
        );
        assert!(
            !find(&menus, "streamglass::ThemeDark")
                .unwrap()
                .is_disabled(),
            "theme only needs active"
        );
        let detached = MenuState {
            role: MenuWindowRole::Detached,
            selected: true,
            ..ready_main()
        };
        let menus = build_native_menus(&detached);
        assert!(
            find(&menus, "streamglass::DetachInspector")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&menus, "streamglass::FocusSearch")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&menus, "streamglass::InspectorPositionRight")
                .unwrap()
                .is_disabled()
        );
        assert!(
            !find(&menus, "streamglass::InspectOverview")
                .unwrap()
                .is_disabled()
        );
        let editor = MenuState {
            role: MenuWindowRole::Editor,
            ..ready_main()
        };
        assert!(
            find(&build_native_menus(&editor), "streamglass::OpenSettings")
                .unwrap()
                .is_disabled()
        );
    }

    #[test]
    fn from_store_tracks_modal_and_sse() {
        let mut store = AppStore::default();
        assert!(!MenuState::from_store(&store, MenuWindowRole::Main).modal);
        store.overlay = ActiveOverlay::CommandPalette;
        assert!(MenuState::from_store(&store, MenuWindowRole::Main).modal);
    }

    #[test]
    fn added_workflow_items_follow_capability_rules() {
        let none = build_native_menus(&MenuState::default());
        for action in [
            "streamglass::CopyAsCurl",
            "streamglass::OpenPausedBreakpoints",
            "streamglass::ToggleSidebar",
            "streamglass::ToggleInspector",
            "streamglass::ViewPinnedRequests",
            "streamglass::FocusSidebarFilter",
            "streamglass::ShowWelcomeTour",
            "streamglass::ShowWalkthrough",
        ] {
            assert!(
                find(&none, action).expect(action).is_disabled(),
                "{action} must be disabled without a window"
            );
        }

        let main = build_native_menus(&ready_main());
        assert!(
            find(&main, "streamglass::CopyAsCurl")
                .unwrap()
                .is_disabled(),
            "Copy as cURL requires an inspectable selection"
        );
        for action in [
            "streamglass::OpenPausedBreakpoints",
            "streamglass::ToggleSidebar",
            "streamglass::ToggleInspector",
            "streamglass::ViewPinnedRequests",
            "streamglass::FocusSidebarFilter",
            "streamglass::ShowWelcomeTour",
            "streamglass::ShowWalkthrough",
        ] {
            assert!(
                !find(&main, action).expect(action).is_disabled(),
                "{action} should be enabled on ready main window"
            );
        }

        let detached = build_native_menus(&MenuState {
            role: MenuWindowRole::Detached,
            selected: true,
            inspectable: true,
            ..ready_main()
        });
        assert!(
            !find(&detached, "streamglass::CopyAsCurl")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&detached, "streamglass::ToggleSidebar")
                .unwrap()
                .is_disabled()
        );
        assert!(
            find(&detached, "streamglass::ViewPinnedRequests")
                .unwrap()
                .is_disabled()
        );
    }
}
