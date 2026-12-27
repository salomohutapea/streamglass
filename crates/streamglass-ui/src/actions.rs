//! GPUI actions, key contexts and key bindings for every implemented Streamglass shortcut.
//!
//! Sources: spec §K, `electron/menu.mjs`, `App.tsx:289,453-466`, `FilterBar.tsx`, `ListSearch.tsx`,
//! `PausedWindow.tsx`, `CommandPalette.tsx`, `Onboarding.tsx`, `Walkthrough.tsx`.
//! Per the §K discrepancy note, `App.tsx` and `menu.mjs` are the source of truth (the
//! shortcut sheet's `planned:true` table rows are implemented and bound here).

use gpui_kit::{App, KeyBinding};

gpui_kit::actions!(
    streamglass,
    [
        // --- Application (Streamglass menu) ---
        Quit,
        Hide,
        HideOthers,
        ShowAll,
        OpenAbout,
        OpenSettings,
        OpenAgentSettings,
        // --- File ---
        OpenConnectDevice,
        OpenSavedSessions,
        ExportCurl,
        ExportRequest,
        ExportResponse,
        ExportSseEvents,
        ExportAll,
        CloseWindow,
        // --- Edit (native roles) ---
        Undo,
        Redo,
        Cut,
        Copy,
        Paste,
        SelectAll,
        // --- Capture ---
        ToggleCapture,
        ToggleProxy,
        DeleteSelected,
        ClearDeviceCaptures,
        ClearCaptures,
        // --- Inspect ---
        InspectOverview,
        InspectRequest,
        InspectResponse,
        InspectEvents,
        InspectConsole,
        InspectPrevTab,
        InspectNextTab,
        DetachInspector,
        // --- Rules ---
        OpenBreakpoints,
        NewBreakpointFromSelection,
        OpenScripts,
        NewScriptFromSelection,
        OpenPausedBreakpoints,
        // --- Tools ---
        OpenTools,
        OpenMapLocal,
        OpenMapRemote,
        OpenRewrite,
        OpenBlock,
        OpenNetworkConditioner,
        OpenJourneys,
        OpenCustomFields,
        OpenAssertions,
        OpenRepeat,
        OpenSavedFilters,
        OpenNotes,
        OpenCompare,
        OpenReplay,
        OpenScenarios,
        OpenCreateMock,
        OpenShare,
        OpenWorkspaces,
        OpenCodecs,
        // --- Certificate / Setup ---
        SetupThisMac,
        SetupIosSimulator,
        SetupIosDevice,
        SetupAndroidEmulator,
        SetupAndroidDevice,
        // --- View ---
        InspectorPositionRight,
        InspectorPositionBelow,
        ToggleInspector,
        ToggleSidebar,
        ViewAllRequests,
        ViewSseRequests,
        ViewPinnedRequests,
        FocusSearch,
        FocusSidebarFilter,
        OpenCommandPalette,
        ThemeLight,
        ThemeDark,
        ToggleTheme,
        ZoomIn,
        ZoomOut,
        ZoomReset,
        ToggleFullScreen,
        // --- Help / Window ---
        OpenShortcutSheet,
        ShowWelcomeTour,
        ShowWalkthrough,
        Minimize,
        WindowZoom,
        BringAllToFront,
        // --- Traffic table ---
        SelectNextRow,
        SelectPrevRow,
        SelectFirstRow,
        SelectLastRow,
        ExtendSelectionDown,
        ExtendSelectionUp,
        SelectAllRows,
        ClearSelection,
        CopyAsCurl,
        PinSelected,
        UndoDelete,
        OpenRowContextMenu,
        ActivateRow,
        // --- Column headers / resizers / splitters ---
        MoveColumnLeft,
        MoveColumnRight,
        ColumnNarrower,
        ColumnWider,
        SplitterDecrease,
        SplitterIncrease,
        // --- Filter bar & sidebar filter ---
        DismissFilter,
        AddFilterCondition,
        ClearSidebarFilter,
        // --- List search (Tools, rule windows) ---
        FocusListSearch,
        ClearListSearch,
        OpenFirstMatch,
        // --- Paused breakpoint window ---
        ContinueGate,
        DropGate,
        // --- Aux windows, tour, walkthrough ---
        CloseAuxWindow,
        TourNext,
        TourPrev,
        TourEnd,
        // --- Command palette ---
        PaletteNext,
        PalettePrev,
        PaletteConfirm,
        PaletteDismiss,
        // --- Code editor (Monaco-compatible shortcuts) ---
        EditorFindNext,
        EditorFindPrev,
        EditorSelectNextOccurrence,
        EditorSelectAllOccurrences,
        EditorSelectLine,
        EditorDeleteLine,
        EditorMoveLineUp,
        EditorMoveLineDown,
        EditorDuplicateLineUp,
        EditorDuplicateLineDown,
        EditorToggleComment,
        EditorInsertLineAbove,
        EditorFold,
        EditorUnfold,
    ]
);

/// Key contexts set with `.key_context(..)` by Phase 3.2 views.
pub mod contexts {
    /// Main window root (toolbar, sidebar, traffic, inspector).
    pub const WORKBENCH: &str = "StreamglassWorkbench";
    /// Focused traffic table scroll area or bulk bar (`App.tsx:454-456`).
    pub const TRAFFIC_TABLE: &str = "TrafficTable";
    /// Traffic filter bar container.
    pub const FILTER_BAR: &str = "FilterBar";
    /// Sidebar search input wrapper.
    pub const SIDEBAR_FILTER: &str = "SidebarFilter";
    /// Focused traffic table column header.
    pub const COLUMN_HEADER: &str = "ColumnHeader";
    /// Focused traffic table column resizer handle.
    pub const COLUMN_RESIZER: &str = "ColumnResizer";
    /// Vertical splitter (sidebar, right inspector): Left/Right.
    pub const SPLITTER_VERTICAL: &str = "SplitterVertical";
    /// Horizontal splitter (below inspector): Up/Down.
    pub const SPLITTER_HORIZONTAL: &str = "SplitterHorizontal";
    /// Live paused breakpoints window.
    pub const PAUSED_WINDOW: &str = "PausedWindow";
    /// Window hosting a searchable list.
    pub const LIST_SEARCH_HOST: &str = "ListSearchHost";
    /// Focused list search input.
    pub const LIST_SEARCH: &str = "ListSearch";
    /// Secondary settings/setup/about/tools window.
    pub const AUX_WINDOW: &str = "AuxWindow";
    /// Onboarding tour / walkthrough overlay.
    pub const TOUR: &str = "StreamglassTour";
    /// Command palette modal overlay.
    pub const COMMAND_PALETTE: &str = "StreamglassCommandPalette";
    /// Any Streamglass code editor wrapper (read-only or editable).
    pub const CODE_EDITOR: &str = "StreamglassCodeEditor";
}

/// Every key binding (GPUI keystroke syntax).
#[must_use]
pub fn key_bindings() -> Vec<KeyBinding> {
    use contexts::{
        AUX_WINDOW, CODE_EDITOR, COLUMN_HEADER, COLUMN_RESIZER, COMMAND_PALETTE, FILTER_BAR,
        LIST_SEARCH, LIST_SEARCH_HOST, PAUSED_WINDOW, SIDEBAR_FILTER, SPLITTER_HORIZONTAL,
        SPLITTER_VERTICAL, TOUR, TRAFFIC_TABLE, WORKBENCH,
    };
    use gpui_kit::component::input as editor_input;

    vec![
        // Application / native roles
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        // Menu accelerators (menu.mjs)
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-shift-d", OpenConnectDevice, None),
        KeyBinding::new("cmd-shift-s", OpenSavedSessions, None),
        KeyBinding::new("cmd-shift-b", OpenBreakpoints, None),
        KeyBinding::new("cmd-shift-p", ToggleCapture, None),
        KeyBinding::new("cmd-shift-k", ToggleProxy, None),
        KeyBinding::new("cmd-1", InspectOverview, None),
        KeyBinding::new("cmd-2", InspectRequest, None),
        KeyBinding::new("cmd-3", InspectResponse, None),
        KeyBinding::new("cmd-4", InspectEvents, None),
        KeyBinding::new("cmd-5", InspectConsole, None),
        KeyBinding::new("cmd-[", InspectPrevTab, None),
        KeyBinding::new("cmd-]", InspectNextTab, None),
        KeyBinding::new("cmd-shift-i", DetachInspector, None),
        KeyBinding::new("cmd-f", FocusSearch, Some(WORKBENCH)),
        KeyBinding::new("cmd-k", OpenCommandPalette, None),
        KeyBinding::new("cmd-/", OpenShortcutSheet, None),
        KeyBinding::new("cmd-=", ZoomIn, None),
        KeyBinding::new("cmd-+", ZoomIn, None),
        KeyBinding::new("cmd--", ZoomOut, None),
        KeyBinding::new("cmd-0", ZoomReset, None),
        // Workbench shortcuts (contextual so they never shadow Input or CODE_EDITOR)
        KeyBinding::new("cmd-shift-f", FocusSidebarFilter, Some(WORKBENCH)),
        KeyBinding::new("cmd-l", ClearCaptures, Some(WORKBENCH)),
        KeyBinding::new("cmd-r", OpenReplay, Some(WORKBENCH)),
        // Bound before TRAFFIC_TABLE's `cmd-c` so the native Edit menu displays ⇧⌘C without
        // colliding with Edit ▸ Copy (⌘C).
        KeyBinding::new("cmd-shift-c", CopyAsCurl, Some(WORKBENCH)),
        KeyBinding::new("cmd-z", UndoDelete, Some(WORKBENCH)),
        KeyBinding::new("alt-cmd-s", ToggleSidebar, Some(WORKBENCH)),
        KeyBinding::new("alt-cmd-i", ToggleInspector, Some(WORKBENCH)),
        // Traffic table (App.tsx:458-466)
        KeyBinding::new("down", SelectNextRow, Some(TRAFFIC_TABLE)),
        KeyBinding::new("up", SelectPrevRow, Some(TRAFFIC_TABLE)),
        KeyBinding::new("cmd-up", SelectFirstRow, Some(TRAFFIC_TABLE)),
        KeyBinding::new("cmd-down", SelectLastRow, Some(TRAFFIC_TABLE)),
        KeyBinding::new("home", SelectFirstRow, Some(TRAFFIC_TABLE)),
        KeyBinding::new("end", SelectLastRow, Some(TRAFFIC_TABLE)),
        KeyBinding::new("shift-down", ExtendSelectionDown, Some(TRAFFIC_TABLE)),
        KeyBinding::new("shift-up", ExtendSelectionUp, Some(TRAFFIC_TABLE)),
        KeyBinding::new("cmd-a", SelectAllRows, Some(TRAFFIC_TABLE)),
        // Bound first so Capture ▸ Delete Selected Request displays ⌘⌫ instead of bare ⌦.
        KeyBinding::new("cmd-backspace", DeleteSelected, Some(TRAFFIC_TABLE)),
        KeyBinding::new("backspace", DeleteSelected, Some(TRAFFIC_TABLE)),
        KeyBinding::new("delete", DeleteSelected, Some(TRAFFIC_TABLE)),
        KeyBinding::new("cmd-c", CopyAsCurl, Some(TRAFFIC_TABLE)),
        KeyBinding::new("escape", ClearSelection, Some(TRAFFIC_TABLE)),
        KeyBinding::new("shift-f10", OpenRowContextMenu, Some(TRAFFIC_TABLE)),
        KeyBinding::new("enter", ActivateRow, Some(TRAFFIC_TABLE)),
        // Space stays an activation key (Enter/Space on a focused row, like any native list); pinning
        // uses ⌘D ("bookmark") so a stray Space while scrolling never changes data.
        KeyBinding::new("space", ActivateRow, Some(TRAFFIC_TABLE)),
        KeyBinding::new("cmd-d", PinSelected, Some(TRAFFIC_TABLE)),
        KeyBinding::new("cmd-z", Undo, Some(TRAFFIC_TABLE)),
        // Column headers and resizers
        KeyBinding::new("alt-left", MoveColumnLeft, Some(COLUMN_HEADER)),
        KeyBinding::new("alt-right", MoveColumnRight, Some(COLUMN_HEADER)),
        KeyBinding::new("left", ColumnNarrower, Some(COLUMN_RESIZER)),
        KeyBinding::new("right", ColumnWider, Some(COLUMN_RESIZER)),
        // Splitters (±10)
        KeyBinding::new("left", SplitterDecrease, Some(SPLITTER_VERTICAL)),
        KeyBinding::new("right", SplitterIncrease, Some(SPLITTER_VERTICAL)),
        KeyBinding::new("down", SplitterDecrease, Some(SPLITTER_HORIZONTAL)),
        KeyBinding::new("up", SplitterIncrease, Some(SPLITTER_HORIZONTAL)),
        // Filter bar / sidebar filter
        KeyBinding::new("escape", DismissFilter, Some(FILTER_BAR)),
        KeyBinding::new("cmd-enter", AddFilterCondition, Some(FILTER_BAR)),
        KeyBinding::new("escape", ClearSidebarFilter, Some(SIDEBAR_FILTER)),
        // ListSearch (Cmd+F focuses it in windows that host one)
        KeyBinding::new("cmd-f", FocusListSearch, Some(LIST_SEARCH_HOST)),
        KeyBinding::new("escape", ClearListSearch, Some(LIST_SEARCH)),
        KeyBinding::new("enter", OpenFirstMatch, Some(LIST_SEARCH)),
        // Paused breakpoint window
        KeyBinding::new("cmd-enter", ContinueGate, Some(PAUSED_WINDOW)),
        KeyBinding::new("cmd-shift-backspace", DropGate, Some(PAUSED_WINDOW)),
        // Settings / Setup aux windows
        KeyBinding::new("escape", CloseAuxWindow, Some(AUX_WINDOW)),
        // Tour and walkthrough
        KeyBinding::new("right", TourNext, Some(TOUR)),
        KeyBinding::new("left", TourPrev, Some(TOUR)),
        KeyBinding::new("escape", TourEnd, Some(TOUR)),
        // Command palette
        KeyBinding::new("down", PaletteNext, Some(COMMAND_PALETTE)),
        KeyBinding::new("up", PalettePrev, Some(COMMAND_PALETTE)),
        KeyBinding::new("enter", PaletteConfirm, Some(COMMAND_PALETTE)),
        KeyBinding::new("escape", PaletteDismiss, Some(COMMAND_PALETTE)),
        // Code editor (Monaco-compatible Find/Replace, navigation, and line editing)
        KeyBinding::new("cmd-f", editor_input::Search, Some(CODE_EDITOR)),
        KeyBinding::new("alt-cmd-f", editor_input::Replace, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-shift-h", editor_input::Replace, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-g", EditorFindNext, Some(CODE_EDITOR)),
        KeyBinding::new("f3", EditorFindNext, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-shift-g", EditorFindPrev, Some(CODE_EDITOR)),
        KeyBinding::new("shift-f3", EditorFindPrev, Some(CODE_EDITOR)),
        KeyBinding::new("alt-cmd-enter", editor_input::ReplaceAll, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-shift-1", editor_input::ReplaceNext, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-d", EditorSelectNextOccurrence, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-shift-l", EditorSelectAllOccurrences, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-l", EditorSelectLine, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-shift-k", EditorDeleteLine, Some(CODE_EDITOR)),
        KeyBinding::new("alt-up", EditorMoveLineUp, Some(CODE_EDITOR)),
        KeyBinding::new("alt-down", EditorMoveLineDown, Some(CODE_EDITOR)),
        KeyBinding::new("alt-shift-up", EditorDuplicateLineUp, Some(CODE_EDITOR)),
        KeyBinding::new("alt-shift-down", EditorDuplicateLineDown, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-/", EditorToggleComment, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-shift-enter", EditorInsertLineAbove, Some(CODE_EDITOR)),
        KeyBinding::new("cmd-y", editor_input::Redo, Some(CODE_EDITOR)),
        KeyBinding::new("alt-cmd-[", EditorFold, Some(CODE_EDITOR)),
        KeyBinding::new("alt-cmd-]", EditorUnfold, Some(CODE_EDITOR)),
        // Search panel inside editors: keep Find Next/Prev and Replace shortcuts working
        KeyBinding::new("alt-cmd-f", editor_input::Replace, Some("SearchPanel")),
        KeyBinding::new("cmd-shift-h", editor_input::Replace, Some("SearchPanel")),
        KeyBinding::new("cmd-g", EditorFindNext, Some("SearchPanel")),
        KeyBinding::new("f3", EditorFindNext, Some("SearchPanel")),
        KeyBinding::new("cmd-shift-g", EditorFindPrev, Some("SearchPanel")),
        KeyBinding::new("shift-f3", EditorFindPrev, Some("SearchPanel")),
        KeyBinding::new(
            "alt-cmd-enter",
            editor_input::ReplaceAll,
            Some("SearchPanel"),
        ),
        KeyBinding::new(
            "cmd-shift-1",
            editor_input::ReplaceNext,
            Some("SearchPanel"),
        ),
    ]
}

/// Register every key binding with GPUI.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(key_bindings());
}

// ---------------------------------------------------------------------------
// Shortcut sheet data (corrected per §K discrepancy)
// ---------------------------------------------------------------------------

/// Group heading in the keyboard shortcut sheet overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutGroup {
    General,
    Capture,
    Table,
    Inspector,
    Rules,
    Tools,
    Editor,
}

impl ShortcutGroup {
    /// All shortcut groups in sheet display order.
    pub const ALL: [ShortcutGroup; 7] = [
        Self::General,
        Self::Capture,
        Self::Table,
        Self::Inspector,
        Self::Rules,
        Self::Tools,
        Self::Editor,
    ];

    /// Human-readable group title.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Capture => "Capture",
            Self::Table => "Table",
            Self::Inspector => "Inspector",
            Self::Rules => "Rules",
            Self::Tools => "Tools",
            Self::Editor => "Code editor",
        }
    }
}

/// One row of the keyboard shortcut sheet (`dialog.shortcut-sheet`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutSpec {
    pub group: ShortcutGroup,
    pub label: &'static str,
    /// macOS glyph form shown in `<kbd>`. Separate alternatives with `" or "`.
    pub keys: &'static str,
}

/// Implemented shortcuts only (the sheet's Cmd+K placeholders in Rules/Tools are dropped).
pub const SHORTCUTS: &[ShortcutSpec] = &[
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Command palette",
        keys: "⌘K",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Keyboard shortcuts",
        keys: "⌘/",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Settings",
        keys: "⌘,",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Connect device",
        keys: "⇧⌘D",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Saved capture sessions",
        keys: "⇧⌘S",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Filter sidebar",
        keys: "⇧⌘F",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Toggle sidebar",
        keys: "⌥⌘S",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Toggle inspector",
        keys: "⌥⌘I",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Zoom in",
        keys: "⌘=",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Zoom out",
        keys: "⌘-",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Actual size",
        keys: "⌘0",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Close window",
        keys: "⌘W",
    },
    ShortcutSpec {
        group: ShortcutGroup::General,
        label: "Toggle full screen",
        keys: "⌃⌘F",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Pause or resume capture and rules",
        keys: "⇧⌘P",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Stop or start proxy",
        keys: "⇧⌘K",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Find in captured traffic",
        keys: "⌘F",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Add search condition (in filter bar)",
        keys: "⌘↵",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Close filter bar (in filter bar)",
        keys: "Esc",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Clear all requests",
        keys: "⌘L",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Edit and resend selected",
        keys: "⌘R",
    },
    ShortcutSpec {
        group: ShortcutGroup::Capture,
        label: "Undo delete",
        keys: "⌘Z",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Move selection",
        keys: "↑ ↓",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "First or last request",
        keys: "⌘↑ or Home / ⌘↓ or End",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Extend selection",
        keys: "⇧↑ ⇧↓",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Add or remove from selection",
        keys: "⌘Click",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Select range",
        keys: "⇧Click",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Select all visible",
        keys: "⌘A",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Pin or unpin selected",
        keys: "⌘D",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Delete selected",
        keys: "⌘⌫ or ⌫ or ⌦",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Copy as cURL",
        keys: "⇧⌘C or ⌘C",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Open focused request",
        keys: "↵ or Space",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Request actions",
        keys: "⇧F10",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Clear selection",
        keys: "Esc",
    },
    ShortcutSpec {
        group: ShortcutGroup::Table,
        label: "Move column",
        keys: "⌥← ⌥→",
    },
    ShortcutSpec {
        group: ShortcutGroup::Inspector,
        label: "Overview",
        keys: "⌘1",
    },
    ShortcutSpec {
        group: ShortcutGroup::Inspector,
        label: "Request",
        keys: "⌘2",
    },
    ShortcutSpec {
        group: ShortcutGroup::Inspector,
        label: "Response",
        keys: "⌘3",
    },
    ShortcutSpec {
        group: ShortcutGroup::Inspector,
        label: "SSE events",
        keys: "⌘4",
    },
    ShortcutSpec {
        group: ShortcutGroup::Inspector,
        label: "Script console",
        keys: "⌘5",
    },
    ShortcutSpec {
        group: ShortcutGroup::Inspector,
        label: "Previous or next tab",
        keys: "⌘[ ⌘]",
    },
    ShortcutSpec {
        group: ShortcutGroup::Inspector,
        label: "Detach inspector",
        keys: "⇧⌘I",
    },
    ShortcutSpec {
        group: ShortcutGroup::Rules,
        label: "Breakpoint rules",
        keys: "⇧⌘B",
    },
    ShortcutSpec {
        group: ShortcutGroup::Rules,
        label: "Continue paused request",
        keys: "⌘↵",
    },
    ShortcutSpec {
        group: ShortcutGroup::Rules,
        label: "Drop paused request",
        keys: "⇧⌘⌫",
    },
    ShortcutSpec {
        group: ShortcutGroup::Rules,
        label: "Save rule (rule editor)",
        keys: "⌘S or ⌘↵",
    },
    ShortcutSpec {
        group: ShortcutGroup::Rules,
        label: "Move rule",
        keys: "⌥↑ ⌥↓",
    },
    ShortcutSpec {
        group: ShortcutGroup::Rules,
        label: "Expand or collapse folder",
        keys: "→ ←",
    },
    ShortcutSpec {
        group: ShortcutGroup::Tools,
        label: "Search tools",
        keys: "⌘F",
    },
    ShortcutSpec {
        group: ShortcutGroup::Tools,
        label: "Open first match",
        keys: "↵",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Find and replace",
        keys: "⌥⌘F or ⇧⌘H",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Find next or previous",
        keys: "⌘G or ⇧⌘G",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Select next or all occurrences",
        keys: "⌘D or ⇧⌘L",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Select or delete line",
        keys: "⌘L or ⇧⌘K",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Move line up or down",
        keys: "⌥↑ ⌥↓",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Duplicate line up or down",
        keys: "⌥⇧↑ ⌥⇧↓",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Toggle line comment",
        keys: "⌘/",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Insert line above",
        keys: "⇧⌘↵",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Fold or unfold block",
        keys: "⌥⌘[ ⌥⌘]",
    },
    ShortcutSpec {
        group: ShortcutGroup::Editor,
        label: "Redo",
        keys: "⌘Y",
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::Action as _;

    #[test]
    fn actions_live_in_streamglass_namespace() {
        assert_eq!(ToggleCapture.name(), "streamglass::ToggleCapture");
        assert_eq!(OpenCommandPalette.name(), "streamglass::OpenCommandPalette");
    }

    #[test]
    fn menu_accelerators_are_bound() {
        let bindings = key_bindings();
        let find = |keys: &'static str, ctx_free: bool| {
            let typed = [gpui_kit::Keystroke::parse(keys).expect("valid keystroke")];
            bindings.iter().any(|b| {
                b.match_keystrokes(&typed) == Some(false) && (!ctx_free || b.predicate().is_none())
            })
        };
        for keys in [
            "cmd-,",
            "cmd-shift-d",
            "cmd-shift-s",
            "cmd-shift-b",
            "cmd-shift-p",
            "cmd-shift-k",
            "cmd-1",
            "cmd-5",
            "cmd-[",
            "cmd-]",
            "cmd-shift-i",
            "cmd-k",
            "cmd-/",
            "cmd-=",
            "cmd--",
            "cmd-0",
        ] {
            assert!(find(keys, true), "missing global binding {keys}");
        }
        for keys in [
            "cmd-f",
            "cmd-z",
            "cmd-l",
            "cmd-r",
            "cmd-shift-c",
            "alt-cmd-s",
            "alt-cmd-i",
            "cmd-up",
            "cmd-down",
            "cmd-backspace",
            "cmd-shift-backspace",
            "space",
            "shift-down",
            "cmd-a",
            "backspace",
            "cmd-c",
            "shift-f10",
            "cmd-enter",
            "cmd-shift-f",
            "alt-cmd-f",
            "cmd-g",
            "cmd-shift-g",
            "f3",
            "shift-f3",
            "cmd-d",
            "cmd-shift-l",
            "alt-up",
            "alt-down",
            "alt-shift-up",
            "alt-shift-down",
            "alt-cmd-[",
            "alt-cmd-]",
        ] {
            assert!(find(keys, false), "missing contextual binding {keys}");
        }
        for keys in [
            "cmd-f",
            "cmd-c",
            "cmd-a",
            "cmd-x",
            "cmd-v",
            "cmd-z",
            "cmd-shift-z",
            "cmd-l",
            "cmd-r",
            "space",
        ] {
            assert!(
                !find(keys, true),
                "binding {keys} must not have None context so it cannot shadow Input or Root"
            );
        }

        // First binding for CopyAsCurl and DeleteSelected determines their native NSMenu glyph.
        let first_for = |name: &str| {
            bindings
                .iter()
                .find(|b| b.action().name() == name)
                .expect("action bound")
        };
        assert_eq!(
            first_for("streamglass::CopyAsCurl")
                .match_keystrokes(&[gpui_kit::Keystroke::parse("cmd-shift-c").unwrap()]),
            Some(false)
        );
        assert_eq!(
            first_for("streamglass::DeleteSelected")
                .match_keystrokes(&[gpui_kit::Keystroke::parse("cmd-backspace").unwrap()]),
            Some(false)
        );
        assert_eq!(
            first_for("streamglass::PinSelected")
                .match_keystrokes(&[gpui_kit::Keystroke::parse("cmd-d").unwrap()]),
            Some(false)
        );
    }

    #[test]
    fn shortcut_sheet_covers_every_group() {
        for group in ShortcutGroup::ALL {
            assert!(
                SHORTCUTS.iter().any(|s| s.group == group),
                "{}",
                group.label()
            );
        }
        assert!(SHORTCUTS.iter().any(|s| s.keys == "⇧⌘F"));
        assert!(SHORTCUTS.iter().any(|s| s.keys == "⌘[ ⌘]"));
    }
}
