//! Root view and split-pane layout for the main workbench window.

use std::time::Duration;

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::base::InteractiveElementExt as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyView, App, AppContext as _, Context, DragMoveEvent, Entity, ExternalPaths,
    FocusHandle, InteractiveElement as _, IntoElement, MouseButton, MouseMoveEvent,
    ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    Window, deferred, div,
};

use super::common::{self, TooltipText as _};
use super::device_switcher::SwitcherMenu;
use super::filter_bar::FilterBar;
use super::footer;
use super::panels::SectionPanels;
use super::sections;
use super::sidebar::{self, Sidebar};
use super::toolbar::Toolbar;
use super::traffic_table::TrafficTable;
use crate::actions::{
    ClearCaptures, ClearDeviceCaptures, CopyAsCurl, DeleteSelected, DetachInspector, ExportAll,
    ExportCurl, ExportRequest, ExportResponse, ExportSseEvents, FocusSearch, FocusSidebarFilter,
    InspectConsole, InspectEvents, InspectNextTab, InspectOverview, InspectPrevTab, InspectRequest,
    InspectResponse, InspectorPositionBelow, InspectorPositionRight, NewBreakpointFromSelection,
    NewScriptFromSelection, OpenAppPicker, OpenCommandPalette, OpenCreateMock, OpenDeviceSwitcher,
    OpenShare, OpenShortcutSheet, PinSelected, ShowActivitySection, ShowInspectSection,
    ShowLogsSection, ShowNetworkSection, ShowOverviewSection, ShowProfilerSection,
    ShowScreenSection, ShowSimulateSection, ShowStorageSection, ShowWalkthrough, ShowWelcomeTour,
    SplitterDecrease, SplitterIncrease, ToggleCapture, ToggleInspector, ToggleProxy, ToggleSidebar,
    UndoDelete, ViewAllRequests, ViewPinnedRequests, ViewSseRequests, contexts,
};
use crate::bridge::{ExportKind, ToolId, UtilityWindowRoute};
use crate::components;
use crate::prefs::{self, InspectorPosition};
use crate::shell::ShellSection;
use crate::state::{ActiveOverlay, AppStore, InspectorLayout, InspectorTab, Library, StoreEvent};
use crate::theme::{
    ActiveStreamglassTheme, Color, StreamglassPalette, metrics, motion, typography,
};

/// How often the root expires toasts (undo-delete commits when its toast closes).
const TOAST_TICK: Duration = Duration::from_millis(250);
/// Hover-intent delay before the collapsed sidebar rail expands over the table.
const SIDEBAR_RAIL_INTENT_MS: u64 = components::INTENT_MS;

/// Outcome of processing a pointer move against the unpinned sidebar rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailHoverAction {
    None,
    Collapse,
    ScheduleExpand(u64),
}

/// Debounces pointer passes across the collapsed sidebar rail so passing through does not
/// flash the floating sidebar panel.
#[derive(Debug, Default)]
struct RailHoverIntent {
    pending: bool,
    generation: u64,
}

impl RailHoverIntent {
    fn on_move(&mut self, currently_expanded: bool, inside: bool) -> RailHoverAction {
        if currently_expanded {
            self.pending = false;
            if inside {
                RailHoverAction::None
            } else {
                RailHoverAction::Collapse
            }
        } else if inside {
            if self.pending {
                RailHoverAction::None
            } else {
                self.pending = true;
                self.generation = self.generation.wrapping_add(1);
                RailHoverAction::ScheduleExpand(self.generation)
            }
        } else {
            self.cancel();
            RailHoverAction::None
        }
    }

    fn promote(&mut self, generation: u64) -> bool {
        if self.pending && self.generation == generation {
            self.pending = false;
            true
        } else {
            false
        }
    }

    fn cancel(&mut self) {
        if self.pending {
            self.pending = false;
            self.generation = self.generation.wrapping_add(1);
        }
    }
}

/// Which splitter is being dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Split {
    Sidebar,
    InspectorWidth,
    InspectorHeight,
}

/// Drag payload for splitters.
#[derive(Clone, Copy)]
struct SplitDrag(Split);

struct EmptyGhost;

impl Render for EmptyGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Live splitter value while dragging (committed to prefs once on release).
#[derive(Debug, Clone, Copy, PartialEq)]
struct LiveSplit {
    split: Split,
    value: f32,
}

/// Clamp a sidebar drag (180-420).
#[must_use]
pub fn sidebar_drag_width(pointer_x: f32) -> f32 {
    prefs::clamp_sidebar_width(pointer_x)
}

/// Right inspector width from the pointer (window edge minus pointer).
#[must_use]
pub fn inspector_drag_width(pointer_x: f32, window_width: f32) -> f32 {
    window_width - pointer_x
}

/// Below inspector height from the pointer (above the footer).
#[must_use]
pub fn inspector_drag_height(pointer_y: f32, window_height: f32) -> f32 {
    window_height - metrics::FOOTER_HEIGHT - pointer_y
}

/// Visual width during a live right-inspector drag, plus whether releasing will hide it.
fn live_inspector_width_preview(raw: f32, window_width: f32) -> (f32, bool) {
    if raw < metrics::INSPECTOR_WIDTH_HIDE_BELOW {
        (raw.clamp(0.0, metrics::INSPECTOR_WIDTH_HIDE_BELOW), true)
    } else {
        (prefs::clamp_inspector_width(raw, window_width), false)
    }
}

/// Visual height during a live below-inspector drag, plus whether releasing will hide it.
fn live_inspector_height_preview(raw: f32, window_height: f32) -> (f32, bool) {
    if raw < metrics::INSPECTOR_HEIGHT_HIDE_BELOW {
        (raw.clamp(0.0, metrics::INSPECTOR_HEIGHT_HIDE_BELOW), true)
    } else {
        (prefs::clamp_inspector_height(raw, window_height), false)
    }
}

/// Root of the main window.
pub struct WorkbenchRoot {
    store: Entity<AppStore>,
    focus: FocusHandle,
    toolbar: Entity<Toolbar>,
    sidebar: Entity<Sidebar>,
    filter_bar: Entity<FilterBar>,
    table: Entity<TrafficTable>,
    /// Device-first shell's Overview; built the first time it is shown.
    panels: SectionPanels,
    /// Phase 3.3 mounts `InspectorPanel` (and `OverlayHost` above everything) here.
    inspector: Option<AnyView>,
    overlay_host: Option<AnyView>,
    split_focus: [FocusHandle; 3],
    live_split: Option<LiveSplit>,
    rail_hover_intent: RailHoverIntent,
    rail_hover_task: Option<Task<()>>,
    /// Toast-expiry ticker; alive only while toasts are showing.
    toast_ticker: Option<Task<()>>,
    _subscription: Subscription,
    _toast_observer: Subscription,
    /// Whether the update banner was showing at the last store change; flipping re-renders the
    /// root because the banner sits in layout flow between the toolbar and the body.
    banner_shown: bool,
}

impl WorkbenchRoot {
    /// Construct the main workbench root view and start the toast-expiry ticker.
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let subscription = cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
            if matches!(event, StoreEvent::Changed) {
                cx.notify();
            }
        });
        let toolbar = cx.new(|cx| Toolbar::new(window, cx));
        let sidebar = cx.new(|cx| Sidebar::new(window, cx));
        let filter_bar = cx.new(|cx| FilterBar::new(window, cx));
        let table = cx.new(|cx| TrafficTable::new(window, cx));
        // Toast pushes notify the store; start the expiry ticker on demand instead of waking
        // four times a second forever.
        let toast_observer = cx.observe(&store, |this: &mut Self, store, cx| {
            this.ensure_toast_ticker(cx);
            let shown = store.read(cx).visible_update().is_some();
            if shown != this.banner_shown {
                this.banner_shown = shown;
                cx.notify();
            }
        });
        let banner_shown = store.read(cx).visible_update().is_some();
        let focus = cx.focus_handle();
        table.update(cx, |t, cx| t.focus(window, cx));
        Self {
            store,
            focus,
            toolbar,
            sidebar,
            filter_bar,
            table,
            panels: SectionPanels::default(),
            inspector: None,
            overlay_host: None,
            split_focus: [
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
            ],
            live_split: None,
            rail_hover_intent: RailHoverIntent::default(),
            rail_hover_task: None,
            toast_ticker: None,
            _subscription: subscription,
            _toast_observer: toast_observer,
            banner_shown,
        }
    }

    /// Start the 250 ms toast-expiry ticker if toasts are showing and it is not running. It stops
    /// itself once the toast list is empty.
    fn ensure_toast_ticker(&mut self, cx: &mut Context<Self>) {
        if self.toast_ticker.is_some() || self.store.read(cx).toasts.is_empty() {
            return;
        }
        self.toast_ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TOAST_TICK).await;
                let keep = this.update(cx, |this, cx| {
                    common::tick_toasts(cx);
                    let keep = !this.store.read(cx).toasts.is_empty();
                    if !keep {
                        this.toast_ticker = None;
                    }
                    keep
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Phase 3.3: mount the read-only inspector view into the split pane.
    pub fn mount_inspector(&mut self, view: AnyView, cx: &mut Context<Self>) {
        self.inspector = Some(view);
        cx.notify();
    }

    /// Phase 3.3: mount the overlay host (palette, sheets, toasts, dialogs).
    pub fn mount_overlay_host(&mut self, view: AnyView, cx: &mut Context<Self>) {
        self.overlay_host = Some(view);
        cx.notify();
    }

    /// Return the mounted traffic table entity.
    #[must_use]
    pub fn traffic_table(&self) -> &Entity<TrafficTable> {
        &self.table
    }

    /// Screenshot-harness accessor (feature `screenshot-harness` only; no behavior change):
    /// lets the off-screen harness drive sidebar-local state (device editor, tree expansion).
    #[cfg(feature = "screenshot-harness")]
    #[must_use]
    pub fn harness_sidebar(&self) -> &Entity<Sidebar> {
        &self.sidebar
    }

    fn layout(&self, window: &Window, cx: &App) -> (InspectorLayout, bool) {
        let size = window.viewport_size();
        let (w, h) = (zoom::logical(size.width), zoom::logical(size.height));
        let mut layout = self.store.read(cx).inspector_layout(w, h);
        let mut will_hide = false;
        match self.live_split {
            Some(LiveSplit {
                split: Split::InspectorWidth,
                value,
            }) => {
                let (preview, hide) = live_inspector_width_preview(value, w);
                layout.width = preview;
                will_hide = hide;
            }
            Some(LiveSplit {
                split: Split::InspectorHeight,
                value,
            }) => {
                let (preview, hide) = live_inspector_height_preview(value, h);
                layout.height = preview;
                will_hide = hide;
            }
            _ => {}
        }
        (layout, will_hide)
    }

    // --- actions -----------------------------------------------------------------------

    fn focused_record(&self, cx: &App) -> Option<String> {
        self.store.read(cx).selection.focused_id.clone()
    }

    /// File ▸ Export Selected: the multi-row selection (one ZIP) or the focused row.
    fn export_focused(&mut self, kind: ExportKind, cx: &mut Context<Self>) {
        let ids: Vec<String> = {
            let s = self.store.read(cx);
            if s.selection.bulk_count() >= 2 {
                s.filtered_and_sorted_records()
                    .into_iter()
                    .filter(|r| s.selection.selected_ids.contains(&r.id))
                    .filter(|r| common::can_copy_curl(Some(r), false))
                    .map(|r| r.id.clone())
                    .collect()
            } else {
                s.selected_row()
                    .filter(|r| common::can_copy_curl(Some(r), false))
                    .map(|r| vec![r.id.clone()])
                    .unwrap_or_default()
            }
        };
        common::export_targets(ids, kind, cx);
    }

    fn set_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        common::update_store(cx, true, |s, _| {
            s.inspector_tab = tab;
            if s.prefs.inspector_hidden {
                s.set_inspector_hidden(false);
            }
        });
    }

    fn cycle_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let current = self.store.read(cx).inspector_tab;
        let next = crate::inspector::panel::cycle_inspector_tab(current, delta);
        self.set_tab(next, cx);
    }

    fn set_overlay(&mut self, overlay: ActiveOverlay, cx: &mut Context<Self>) {
        // `open_overlay` also cancels any in-flight exit animation (all callers open an overlay).
        common::update_store(cx, true, |s, _| s.open_overlay(overlay));
    }

    fn tool_for_focused(&mut self, tool: ToolId, cx: &mut Context<Self>) {
        let record = self.focused_record(cx);
        common::open_tool(tool, record, cx);
    }

    fn nudge_split(
        &mut self,
        split: Split,
        delta: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let size = window.viewport_size();
        let (w, h) = (zoom::logical(size.width), zoom::logical(size.height));
        let (layout, _) = self.layout(window, cx);
        common::update_store(cx, false, |s, _| match split {
            Split::Sidebar => s.set_sidebar_width(s.prefs.sidebar_width + delta),
            Split::InspectorWidth => s.drag_inspector_width(layout.width + delta, w),
            Split::InspectorHeight => s.drag_inspector_height(layout.height + delta, h),
        });
    }

    fn reset_split(&mut self, split: Split, window: &Window, cx: &mut Context<Self>) {
        self.live_split = None;
        let size = window.viewport_size();
        let (w, h) = (zoom::logical(size.width), zoom::logical(size.height));
        common::update_store(cx, false, |s, _| match split {
            Split::Sidebar => s.set_sidebar_width(metrics::SIDEBAR_WIDTH_DEFAULT),
            Split::InspectorWidth => s.drag_inspector_width(metrics::INSPECTOR_WIDTH_DEFAULT, w),
            Split::InspectorHeight => s.drag_inspector_height(metrics::INSPECTOR_HEIGHT_DEFAULT, h),
        });
    }

    fn focused_split(&self, window: &Window) -> Option<Split> {
        [
            Split::Sidebar,
            Split::InspectorWidth,
            Split::InspectorHeight,
        ]
        .into_iter()
        .zip(&self.split_focus)
        .find(|(_, handle)| handle.is_focused(window))
        .map(|(split, _)| split)
    }

    fn commit_split(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(live) = self.live_split.take() else {
            return;
        };
        let size = window.viewport_size();
        let (w, h) = (zoom::logical(size.width), zoom::logical(size.height));
        common::update_store(cx, false, |s, _| match live.split {
            Split::Sidebar => s.set_sidebar_width(live.value),
            Split::InspectorWidth => s.drag_inspector_width(live.value, w),
            Split::InspectorHeight => s.drag_inspector_height(live.value, h),
        });
    }

    /// Width taken by the device-first shell's section rail left of the sidebar.
    fn shell_rail_offset(&self, cx: &App) -> f32 {
        if self.store.read(cx).device_shell_enabled() {
            metrics::SECTION_RAIL_WIDTH
        } else {
            0.
        }
    }

    /// Whether the sidebar is on screen: always without the shell, only in Network with it.
    fn sidebar_shown(&self, cx: &App) -> bool {
        let s = self.store.read(cx);
        !s.device_shell_enabled() || s.shell_section() == ShellSection::Network
    }

    fn show_section(&mut self, section: ShellSection, cx: &mut Context<Self>) {
        if self.store.read(cx).device_shell_enabled() {
            sections::go_to_section(section, cx);
        }
    }

    fn open_switcher(&mut self, menu: SwitcherMenu, window: &mut Window, cx: &mut Context<Self>) {
        let switcher = self.toolbar.read(cx).device_switcher().clone();
        switcher.update(cx, |d, cx| d.toggle(menu, window, cx));
    }

    fn on_split_move(
        &mut self,
        event: &DragMoveEvent<SplitDrag>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let split = event.drag(cx).0;
        let size = window.viewport_size();
        let pos = event.event.position;
        let value = match split {
            Split::Sidebar => sidebar_drag_width(zoom::logical(pos.x) - self.shell_rail_offset(cx)),
            Split::InspectorWidth => {
                inspector_drag_width(zoom::logical(pos.x), zoom::logical(size.width))
            }
            Split::InspectorHeight => {
                inspector_drag_height(zoom::logical(pos.y), zoom::logical(size.height))
            }
        };
        let next = Some(LiveSplit { split, value });
        if self.live_split != next {
            self.live_split = next;
            if split == Split::Sidebar && self.store.read(cx).prefs.sidebar_pinned {
                // Update sidebar width live without persisting every pointer move, and notify
                // the sidebar so its own render reflects the live drag width immediately.
                self.store.update(cx, |s, _| s.prefs.sidebar_width = value);
                self.sidebar.update(cx, |_, cx| cx.notify());
            }
            cx.notify();
        }
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).prefs.sidebar_pinned || !self.sidebar_shown(cx) {
            self.rail_hover_intent.cancel();
            self.rail_hover_task = None;
            return;
        }
        let hovered = self.sidebar.read(cx).rail_hovered();
        let edge = if hovered {
            metrics::SIDEBAR_HOVER_WIDTH
        } else {
            metrics::SIDEBAR_RAIL_WIDTH
        };
        let x = zoom::logical(event.position.x) - self.shell_rail_offset(cx);
        let inside =
            (0. ..edge).contains(&x) && f32::from(event.position.y) > metrics::TOOLBAR_HEIGHT;
        match self.rail_hover_intent.on_move(hovered, inside) {
            RailHoverAction::None => {
                if !inside && !hovered {
                    self.rail_hover_task = None;
                }
            }
            RailHoverAction::Collapse => {
                self.rail_hover_task = None;
                self.sidebar
                    .update(cx, |s, cx| s.set_rail_hovered(false, cx));
            }
            RailHoverAction::ScheduleExpand(generation) => {
                self.rail_hover_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(SIDEBAR_RAIL_INTENT_MS))
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        this.rail_hover_task = None;
                        if this.rail_hover_intent.promote(generation)
                            && !this.store.read(cx).prefs.sidebar_pinned
                        {
                            this.sidebar
                                .update(cx, |s, cx| s.set_rail_hovered(true, cx));
                        }
                    });
                }));
            }
        }
    }

    // --- rendering ---------------------------------------------------------------------

    fn splitter(
        &self,
        split: Split,
        palette: &StreamglassPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vertical = split != Split::InspectorHeight;
        let palette_copy = *palette;
        let handle = &self.split_focus[split as usize];
        let dragging = self.live_split.is_some_and(|l| l.split == split);
        let focused = handle.is_focused(window);
        let active = dragging || (focused && window.last_input_was_keyboard());
        let thickness = match split {
            Split::Sidebar | Split::InspectorWidth => metrics::SIDEBAR_SPLITTER,
            Split::InspectorHeight => metrics::INSPECTOR_BELOW_SPLITTER,
        };
        let (id, tooltip) = match split {
            Split::Sidebar => (
                "sidebar-splitter",
                "Drag to resize sidebar · Double-click to reset",
            ),
            Split::InspectorWidth => (
                "inspector-splitter-v",
                "Drag to resize inspector · Double-click to reset",
            ),
            Split::InspectorHeight => (
                "inspector-splitter-h",
                "Drag to resize inspector · Double-click to reset",
            ),
        };
        let accent = palette.accent.to_hsla();
        let focus_wash = palette.accent.opacity(0.12).to_hsla();
        let line_color = if active {
            accent
        } else {
            palette.line.to_hsla()
        };
        let hairline = if vertical {
            div()
                .w(px(if active { 2. } else { 1. }))
                .h_full()
                .bg(line_color)
                .group_hover(id, move |s| s.w(px(2.)).bg(accent))
        } else {
            div()
                .h(px(if active { 2. } else { 1. }))
                .w_full()
                .bg(line_color)
                .group_hover(id, move |s| s.h(px(2.)).bg(accent))
        };
        div()
            .id(id)
            .group(id)
            .key_context(if vertical {
                contexts::SPLITTER_VERTICAL
            } else {
                contexts::SPLITTER_HORIZONTAL
            })
            .track_focus(handle)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .when(vertical, |el| {
                el.w(px(thickness)).h_full().cursor_col_resize()
            })
            .when(!vertical, |el| {
                el.h(px(thickness)).w_full().cursor_row_resize()
            })
            .bg(if active {
                focus_wash
            } else {
                Color::TRANSPARENT.to_hsla()
            })
            .focus_visible(move |s| {
                s.bg(focus_wash)
                    .shadow(components::focus_ring_shadow(&palette_copy))
            })
            .tooltip_text(tooltip)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.split_focus[split as usize].focus(window, cx);
                }),
            )
            .on_double_click(cx.listener(move |this, _, window, cx| {
                this.reset_split(split, window, cx);
            }))
            .on_drag(SplitDrag(split), |_, _, _, cx| cx.new(|_| EmptyGhost))
            .child(hairline)
            .into_any_element()
    }

    fn inspector_slot(&self, palette: &StreamglassPalette) -> AnyElement {
        match &self.inspector {
            Some(view) => div().size_full().child(view.clone()).into_any_element(),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(palette.panel.to_hsla())
                .child(components::empty_state(
                    IconName::PanelRight,
                    "No request selected",
                    Some("Select a request to inspect headers, bodies, and timings.".into()),
                    palette,
                ))
                .into_any_element(),
        }
    }
}

impl Render for WorkbenchRoot {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.live_split.is_some() && !cx.has_active_drag() {
            self.commit_split(window, cx);
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let (layout, inspector_will_hide) = self.layout(window, cx);
        let (pinned, shown, shell_section) = {
            let s = self.store.read(cx);
            (
                s.prefs.sidebar_pinned,
                s.stable_filtered_count(),
                s.device_shell_enabled().then(|| s.shell_section()),
            )
        };

        let traffic = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h(px(metrics::TRAFFIC_MIN_HEIGHT))
            .child(self.filter_bar.clone())
            .child(self.table.clone());

        let content: AnyElement = if layout.hidden {
            traffic.into_any_element()
        } else {
            match layout.position {
                InspectorPosition::Right => div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(traffic)
                    .child(self.splitter(Split::InspectorWidth, &palette, window, cx))
                    .child(components::fade_in(
                        div().flex_none().h_full().w(px(layout.width)).child(
                            div()
                                .size_full()
                                .when(inspector_will_hide, |el| el.opacity(0.45))
                                .child(self.inspector_slot(&palette)),
                        ),
                        "inspector-dock-right",
                        motion::CONTENT_SWAP_MS,
                    ))
                    .into_any_element(),
                InspectorPosition::Below => div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(traffic)
                    .child(self.splitter(Split::InspectorHeight, &palette, window, cx))
                    .child(components::fade_in(
                        div().flex_none().w_full().h(px(layout.height)).child(
                            div()
                                .size_full()
                                .when(inspector_will_hide, |el| el.opacity(0.45))
                                .child(self.inspector_slot(&palette)),
                        ),
                        "inspector-dock-below",
                        motion::CONTENT_SWAP_MS,
                    ))
                    .into_any_element(),
            }
        };

        // Without the shell this is today's workbench; with it, the workbench is the Network
        // section beside the section rail.
        let panel = match shell_section {
            Some(section) if section != ShellSection::Network => {
                self.panels.get(section, window, cx)
            }
            _ => None,
        };
        let header = panel.as_ref().map(|(_, header)| header.clone());
        self.toolbar
            .update(cx, |toolbar, cx| toolbar.set_section_header(header, cx));
        let body = match panel {
            Some((view, _)) => {
                let s = self.store.read(cx);
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(sections::render_section_rail(s, &palette))
                    .child(sections::render_section(&palette, view))
                    // Hidden workbench views must not leave their glass layers on screen.
                    .children(
                        ["sb", "fb", "tbl", "insp"]
                            .into_iter()
                            .map(components::glass_park_scope),
                    )
            }
            _ => div()
                .flex()
                .flex_1()
                .min_h_0()
                .when(shell_section.is_some(), |el| {
                    el.child(sections::render_section_rail(self.store.read(cx), &palette))
                })
                .child(self.sidebar.clone())
                .when(pinned, |el| {
                    el.child(self.splitter(Split::Sidebar, &palette, window, cx))
                })
                .child(content),
        };

        let network_tools = shell_section.is_none_or(|s| s == ShellSection::Network);
        let footer = footer::render_footer(self.store.read(cx), &palette, shown, network_tools, cx);

        // `window_drag_root` hooks the window-sized root so a press that starts on the 52px
        // toolbar keeps moving the window after the pointer leaves it (dragging straight down),
        // and a release anywhere disarms the pending drag.
        let accent = palette.accent.to_hsla();
        components::window_drag_root(div().id("workbench"))
            .key_context(contexts::WORKBENCH)
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(palette.bg.to_hsla())
            .text_color(palette.text.to_hsla())
            .text_size(px(typography::BASE))
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.border_2().border_color(accent))
            .on_drop(cx.listener(|_, paths: &ExternalPaths, _, cx| {
                common::import_rule_paths(paths.paths().to_vec(), cx);
            }))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_drag_move(cx.listener(Self::on_split_move))
            .on_drop(cx.listener(|this, _: &SplitDrag, window, cx| this.commit_split(window, cx)))
            // Capture / proxy / exports
            .on_action(cx.listener(|_, _: &ToggleCapture, _, cx| common::toggle_capture(cx)))
            .on_action(cx.listener(|_, _: &ToggleProxy, _, cx| common::toggle_proxy(cx)))
            .on_action(cx.listener(|_, _: &ExportAll, _, cx| common::export_all(cx)))
            .on_action(cx.listener(|this, _: &ExportCurl, _, cx| {
                this.export_focused(ExportKind::Curl, cx);
            }))
            .on_action(cx.listener(|this, _: &ExportRequest, _, cx| {
                this.export_focused(ExportKind::Request, cx);
            }))
            .on_action(cx.listener(|this, _: &ExportResponse, _, cx| {
                this.export_focused(ExportKind::Response, cx);
            }))
            .on_action(cx.listener(|this, _: &ExportSseEvents, _, cx| {
                this.export_focused(ExportKind::SseEvents, cx);
            }))
            .on_action(cx.listener(|_, _: &ClearCaptures, window, cx| {
                common::confirm_clear_captures(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ClearDeviceCaptures, window, cx| {
                let device = this.store.read(cx).filters.device.clone();
                if device.is_some() {
                    common::confirm_clear_captures(device, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DeleteSelected, _, cx| {
                let targets = {
                    let s = this.store.read(cx);
                    s.selection.targets(&s.visible_ids())
                };
                common::request_delete(targets, cx);
            }))
            .on_action(cx.listener(|_, _: &UndoDelete, _, cx| {
                common::undo_delete(cx);
            }))
            // Menu fallbacks: the table handles these first when it has focus; these keep
            // Edit ▸ Copy as cURL / Pin working when focus is elsewhere in the workbench.
            .on_action(cx.listener(|this, _: &CopyAsCurl, _, cx| {
                this.table
                    .update(cx, |table, cx| table.copy_curl_targets(cx));
            }))
            .on_action(cx.listener(|this, _: &PinSelected, _, cx| {
                this.table.update(cx, |table, cx| table.pin_targets(cx));
            }))
            // Inspector
            .on_action(cx.listener(|this, _: &InspectOverview, _, cx| {
                this.set_tab(InspectorTab::Overview, cx);
            }))
            .on_action(cx.listener(|this, _: &InspectRequest, _, cx| {
                this.set_tab(InspectorTab::Request, cx);
            }))
            .on_action(cx.listener(|this, _: &InspectResponse, _, cx| {
                this.set_tab(InspectorTab::Response, cx);
            }))
            .on_action(cx.listener(|this, _: &InspectEvents, _, cx| {
                this.set_tab(InspectorTab::Events, cx);
            }))
            .on_action(cx.listener(|this, _: &InspectConsole, _, cx| {
                this.set_tab(InspectorTab::Console, cx);
            }))
            .on_action(cx.listener(|this, _: &InspectPrevTab, _, cx| {
                this.cycle_tab(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &InspectNextTab, _, cx| {
                this.cycle_tab(1, cx);
            }))
            .on_action(cx.listener(|this, _: &DetachInspector, _, cx| {
                if let Some(record_id) = this.focused_record(cx) {
                    common::route(UtilityWindowRoute::DetachedInspector { record_id }, cx);
                }
            }))
            .on_action(cx.listener(|_, _: &InspectorPositionRight, _, cx| {
                common::update_store(cx, true, |s, _| {
                    s.choose_inspector_position(InspectorPosition::Right);
                });
            }))
            .on_action(cx.listener(|_, _: &InspectorPositionBelow, _, cx| {
                common::update_store(cx, true, |s, _| {
                    s.choose_inspector_position(InspectorPosition::Below);
                });
            }))
            .on_action(cx.listener(|_, _: &ToggleInspector, _, cx| {
                common::update_store(cx, true, |s, _| {
                    let hidden = !s.prefs.inspector_hidden;
                    s.set_inspector_hidden(hidden);
                });
            }))
            // Rules / tools with the focused record
            .on_action(cx.listener(|this, _: &NewBreakpointFromSelection, _, cx| {
                let record_id = this.focused_record(cx);
                common::route(UtilityWindowRoute::Breakpoints { record_id }, cx);
            }))
            .on_action(cx.listener(|this, _: &NewScriptFromSelection, _, cx| {
                let record_id = this.focused_record(cx);
                common::route(UtilityWindowRoute::Scripts { record_id }, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenCreateMock, _, cx| {
                this.tool_for_focused(ToolId::CreateMock, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenShare, _, cx| {
                this.tool_for_focused(ToolId::Share, cx);
            }))
            // View
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.rail_hover_intent.cancel();
                this.rail_hover_task = None;
                common::update_store(cx, true, |s, _| s.toggle_sidebar_pinned());
            }))
            .on_action(cx.listener(|_, _: &ViewAllRequests, _, cx| {
                common::update_store(cx, true, |s, _| sidebar::select_library(s, Library::All));
            }))
            .on_action(cx.listener(|_, _: &ViewSseRequests, _, cx| {
                common::update_store(cx, true, |s, _| sidebar::select_library(s, Library::Sse));
            }))
            .on_action(cx.listener(|_, _: &ViewPinnedRequests, _, cx| {
                common::update_store(cx, true, |s, _| sidebar::select_library(s, Library::Pinned));
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.filter_bar
                    .update(cx, |f, cx| f.open_and_focus(window, cx));
            }))
            .on_action(cx.listener(|this, _: &FocusSidebarFilter, window, cx| {
                common::update_store(cx, true, |s, _| {
                    if !s.prefs.sidebar_pinned {
                        s.toggle_sidebar_pinned();
                    }
                });
                this.sidebar.update(cx, |s, cx| s.focus_filter(window, cx));
            }))
            // Overlays (rendered by the Phase 3.3 overlay host)
            .on_action(cx.listener(|this, _: &OpenCommandPalette, _, cx| {
                this.set_overlay(ActiveOverlay::CommandPalette, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenShortcutSheet, _, cx| {
                this.set_overlay(ActiveOverlay::ShortcutSheet, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowWelcomeTour, _, cx| {
                this.set_overlay(ActiveOverlay::Onboarding, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowWalkthrough, _, cx| {
                this.set_overlay(ActiveOverlay::Walkthrough, cx);
            }))
            // Device-first shell
            .on_action(cx.listener(|this, _: &ShowOverviewSection, _, cx| {
                this.show_section(ShellSection::Overview, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowActivitySection, _, cx| {
                this.show_section(ShellSection::Activity, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowNetworkSection, _, cx| {
                this.show_section(ShellSection::Network, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowLogsSection, _, cx| {
                this.show_section(ShellSection::Logs, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowStorageSection, _, cx| {
                this.show_section(ShellSection::Storage, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowSimulateSection, _, cx| {
                this.show_section(ShellSection::Simulate, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowInspectSection, _, cx| {
                this.show_section(ShellSection::Inspect, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowProfilerSection, _, cx| {
                this.show_section(ShellSection::Profiler, cx);
            }))
            .on_action(cx.listener(|this, _: &ShowScreenSection, _, cx| {
                this.show_section(ShellSection::Screen, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenDeviceSwitcher, window, cx| {
                this.open_switcher(SwitcherMenu::Device, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenAppPicker, window, cx| {
                this.open_switcher(SwitcherMenu::App, window, cx);
            }))
            // Splitters (±10)
            .on_action(cx.listener(|this, _: &SplitterDecrease, window, cx| {
                if let Some(split) = this.focused_split(window) {
                    // Right inspector grows leftward: ← widens it.
                    let delta = if split == Split::InspectorWidth {
                        metrics::SPLITTER_KEY_STEP
                    } else {
                        -metrics::SPLITTER_KEY_STEP
                    };
                    this.nudge_split(split, delta, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SplitterIncrease, window, cx| {
                if let Some(split) = this.focused_split(window) {
                    let delta = if split == Split::InspectorWidth {
                        -metrics::SPLITTER_KEY_STEP
                    } else {
                        metrics::SPLITTER_KEY_STEP
                    };
                    this.nudge_split(split, delta, window, cx);
                }
            }))
            .child(self.toolbar.clone())
            // In flow, not an overlay: it pushes the workbench down so nothing hides beneath it
            // and pointer events can't reach the filter bar it would otherwise cover.
            .children(crate::overlays::toasts::update_banner("main-update", cx))
            .child(body)
            .child(footer)
            .when(layout.hidden, |el| {
                el.child(components::glass_park_scope("insp"))
            })
            .when_some(self.overlay_host.clone(), |el, host| {
                el.child(deferred(host).with_priority(0))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitter_drag_math() {
        assert_eq!(sidebar_drag_width(10.), metrics::SIDEBAR_WIDTH_MIN);
        assert_eq!(sidebar_drag_width(300.), 300.);
        assert_eq!(sidebar_drag_width(900.), metrics::SIDEBAR_WIDTH_MAX);
        assert_eq!(inspector_drag_width(1000., 1440.), 440.);
        assert_eq!(
            inspector_drag_height(500., 900.),
            900. - metrics::FOOTER_HEIGHT - 500.
        );
    }

    #[test]
    fn live_inspector_preview_clamps_bounds_and_flags_hide_zone() {
        assert_eq!(live_inspector_width_preview(-40., 1440.), (0., true));
        assert_eq!(live_inspector_width_preview(100., 1440.), (100., true));
        assert_eq!(
            live_inspector_width_preview(200., 1440.),
            (metrics::INSPECTOR_WIDTH_MIN, false)
        );
        assert_eq!(
            live_inspector_width_preview(1300., 1440.),
            (1440. - metrics::INSPECTOR_WIDTH_WINDOW_RESERVE, false)
        );
        assert_eq!(live_inspector_height_preview(-10., 900.), (0., true));
        assert_eq!(live_inspector_height_preview(60., 900.), (60., true));
        assert_eq!(
            live_inspector_height_preview(120., 900.),
            (metrics::INSPECTOR_HEIGHT_MIN, false)
        );
        assert_eq!(
            live_inspector_height_preview(850., 900.),
            (900. - metrics::INSPECTOR_HEIGHT_WINDOW_RESERVE, false)
        );
    }

    #[test]
    fn rail_hover_intent_delays_expand_and_cancels_on_pass_through() {
        let mut intent = RailHoverIntent::default();

        // Entering the collapsed rail schedules an expansion.
        let RailHoverAction::ScheduleExpand(gen1) = intent.on_move(false, true) else {
            panic!("expected ScheduleExpand");
        };
        // Moving within the rail before the timer fires does not reset or duplicate it.
        assert_eq!(intent.on_move(false, true), RailHoverAction::None);

        // Passing through (leaving before the timer fires) cancels the pending expansion.
        assert_eq!(intent.on_move(false, false), RailHoverAction::None);
        assert!(!intent.promote(gen1));

        // Re-entering gets a fresh generation; the old generation still cannot promote.
        let RailHoverAction::ScheduleExpand(gen2) = intent.on_move(false, true) else {
            panic!("expected ScheduleExpand");
        };
        assert_ne!(gen1, gen2);
        assert!(!intent.promote(gen1));
        assert!(intent.promote(gen2));
        // Promoting twice is a no-op.
        assert!(!intent.promote(gen2));

        // Once expanded, leaving the expanded region collapses immediately.
        assert_eq!(intent.on_move(true, true), RailHoverAction::None);
        assert_eq!(intent.on_move(true, false), RailHoverAction::Collapse);
    }
}
