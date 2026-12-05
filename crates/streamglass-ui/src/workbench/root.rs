//! Root view and split-pane layout for the main workbench window.

use std::time::Duration;

use crate::zoom::{self, px};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyView, App, AppContext as _, Context, DragMoveEvent, Entity, ExternalPaths,
    FocusHandle, InteractiveElement as _, IntoElement, MouseButton, MouseMoveEvent,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, deferred, div,
};

use super::common;
use super::filter_bar::FilterBar;
use super::footer;
use super::sidebar::{self, Sidebar};
use super::toolbar::Toolbar;
use super::traffic_table::TrafficTable;
use crate::actions::{
    ClearCaptures, ClearDeviceCaptures, DeleteSelected, DetachInspector, ExportAll, ExportCurl,
    ExportRequest, ExportResponse, ExportSseEvents, FocusSearch, FocusSidebarFilter,
    InspectConsole, InspectEvents, InspectOverview, InspectRequest, InspectResponse,
    InspectorPositionBelow, InspectorPositionRight, NewBreakpointFromSelection,
    NewScriptFromSelection, OpenCommandPalette, OpenCreateMock, OpenShare, OpenShortcutSheet,
    ShowWalkthrough, ShowWelcomeTour, SplitterDecrease, SplitterIncrease, ToggleCapture,
    ToggleInspector, ToggleProxy, ToggleSidebar, UndoDelete, ViewAllRequests, ViewPinnedRequests,
    ViewSseRequests, contexts,
};
use crate::bridge::{ExportKind, ToolId, UtilityWindowRoute};
use crate::components;
use crate::prefs::{self, InspectorPosition};
use crate::state::{ActiveOverlay, AppStore, InspectorLayout, InspectorTab, Library, StoreEvent};
use crate::theme::{ActiveStreamglassTheme, StreamglassPalette, metrics, typography};

/// How often the root expires toasts (undo-delete commits when its toast closes).
const TOAST_TICK: Duration = Duration::from_millis(250);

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

/// Root of the main window.
pub struct WorkbenchRoot {
    store: Entity<AppStore>,
    focus: FocusHandle,
    toolbar: Entity<Toolbar>,
    sidebar: Entity<Sidebar>,
    filter_bar: Entity<FilterBar>,
    table: Entity<TrafficTable>,
    /// Phase 3.3 mounts `InspectorPanel` (and `OverlayHost` above everything) here.
    inspector: Option<AnyView>,
    overlay_host: Option<AnyView>,
    split_focus: [FocusHandle; 3],
    live_split: Option<LiveSplit>,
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
            inspector: None,
            overlay_host: None,
            split_focus: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            live_split: None,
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

    fn layout(&self, window: &Window, cx: &App) -> InspectorLayout {
        let size = window.viewport_size();
        let mut layout = self
            .store
            .read(cx)
            .inspector_layout(zoom::logical(size.width), zoom::logical(size.height));
        match self.live_split {
            Some(LiveSplit {
                split: Split::InspectorWidth,
                value,
            }) => layout.width = value,
            Some(LiveSplit {
                split: Split::InspectorHeight,
                value,
            }) => layout.height = value,
            _ => {}
        }
        layout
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

    fn set_overlay(&mut self, overlay: ActiveOverlay, cx: &mut Context<Self>) {
        common::update_store(cx, true, |s, _| s.overlay = overlay);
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
        let layout = self.layout(window, cx);
        common::update_store(cx, false, |s, _| match split {
            Split::Sidebar => s.set_sidebar_width(s.prefs.sidebar_width + delta),
            Split::InspectorWidth => s.drag_inspector_width(layout.width + delta, w),
            Split::InspectorHeight => s.drag_inspector_height(layout.height + delta, h),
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
            Split::Sidebar => sidebar_drag_width(zoom::logical(pos.x)),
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
        if self.store.read(cx).prefs.sidebar_pinned {
            return;
        }
        let hovered = self.sidebar.read(cx).rail_hovered();
        let edge = if hovered {
            metrics::SIDEBAR_HOVER_WIDTH
        } else {
            metrics::SIDEBAR_RAIL_WIDTH
        };
        let inside = zoom::logical(event.position.x) < edge
            && f32::from(event.position.y) > metrics::TOOLBAR_HEIGHT;
        if inside != hovered {
            self.sidebar
                .update(cx, |s, cx| s.set_rail_hovered(inside, cx));
        }
    }

    // --- rendering ---------------------------------------------------------------------

    fn splitter(
        &self,
        split: Split,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vertical = split != Split::InspectorHeight;
        let handle = &self.split_focus[split as usize];
        let dragging = self.live_split.is_some_and(|l| l.split == split);
        let thickness = match split {
            Split::Sidebar | Split::InspectorWidth => metrics::SIDEBAR_SPLITTER,
            Split::InspectorHeight => metrics::INSPECTOR_BELOW_SPLITTER,
        };
        let id = match split {
            Split::Sidebar => "sidebar-splitter",
            Split::InspectorWidth => "inspector-splitter-v",
            Split::InspectorHeight => "inspector-splitter-h",
        };
        div()
            .id(id)
            .key_context(if vertical {
                contexts::SPLITTER_VERTICAL
            } else {
                contexts::SPLITTER_HORIZONTAL
            })
            .track_focus(handle)
            .flex_none()
            .when(vertical, |el| {
                el.w(px(thickness)).h_full().cursor_col_resize()
            })
            .when(!vertical, |el| {
                el.h(px(thickness)).w_full().cursor_row_resize()
            })
            .bg(if dragging {
                palette.splitter_hover()
            } else {
                palette.line
            }
            .to_hsla())
            .hover(|s| s.bg(palette.splitter_hover().to_hsla()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.split_focus[split as usize].focus(window, cx);
                }),
            )
            .on_drag(SplitDrag(split), |_, _, _, cx| cx.new(|_| EmptyGhost))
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
                .text_size(px(typography::BASE))
                .text_color(palette.muted.to_hsla())
                .child(SharedString::from("Select a request to inspect it"))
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
        let layout = self.layout(window, cx);
        let (pinned, shown) = {
            let s = self.store.read(cx);
            (s.prefs.sidebar_pinned, s.filtered_count())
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
                    .child(self.splitter(Split::InspectorWidth, &palette, cx))
                    .child(
                        div()
                            .flex_none()
                            .h_full()
                            .w(px(layout.width))
                            .child(self.inspector_slot(&palette)),
                    )
                    .into_any_element(),
                InspectorPosition::Below => div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .child(traffic)
                    .child(self.splitter(Split::InspectorHeight, &palette, cx))
                    .child(
                        div()
                            .flex_none()
                            .w_full()
                            .h(px(layout.height))
                            .child(self.inspector_slot(&palette)),
                    )
                    .into_any_element(),
            }
        };

        let body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .child(self.sidebar.clone())
            .when(pinned, |el| {
                el.child(self.splitter(Split::Sidebar, &palette, cx))
            })
            .child(content);

        let footer = footer::render_footer(self.store.read(cx), &palette, shown, cx);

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
            .on_action(cx.listener(|_, _: &ToggleSidebar, _, cx| {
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
}
