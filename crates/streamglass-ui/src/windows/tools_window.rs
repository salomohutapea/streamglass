//! Tools window (`LabPanel.tsx` standalone, 1100×…, spec §3.E).
//!
//! A `196px | 1fr` layout (160px below 760px): a "Search tools…" list search and the grouped
//! tool navigation (Traffic, Daily work, Testing, Setup), then the selected tool's panel. Agent
//! (MCP) lives in Settings, not here. Panels are created on first use and kept, so drafts
//! survive switching tools. The update banner also renders here (it is reachable from the main
//! window too, see [`crate::overlays::toasts`]).

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};

use super::compare_diff::ComparePanel;
use super::daily_tools::{DailyEvent, DailyToolsPanel};
use super::testing_tools::{TestingEvent, TestingToolsPanel};
use super::traffic_tools::TrafficToolsPanel;
use super::{compare_diff, ui};
use crate::actions::{ClearListSearch, CloseAuxWindow, FocusListSearch, contexts};
use crate::bridge::ToolId;
use crate::components;
use crate::menu::MenuWindowRole;
use crate::overlays::toasts;
use crate::theme::{StreamglassPalette, metrics, motion, radii, space, typography};

/// Navigation groups in order (`LabPanel.tsx` `toolGroups`).
pub const TOOL_GROUPS: [(&str, &[ToolId]); 4] = [
    (
        "Traffic",
        &[
            ToolId::MapLocal,
            ToolId::MapRemote,
            ToolId::Rewrite,
            ToolId::Block,
            ToolId::NetworkConditioner,
        ],
    ),
    (
        "Daily work",
        &[
            ToolId::Sessions,
            ToolId::Journeys,
            ToolId::CustomFields,
            ToolId::Assertions,
            ToolId::Repeat,
            ToolId::SavedFilters,
            ToolId::Notes,
        ],
    ),
    (
        "Testing",
        &[
            ToolId::Compare,
            ToolId::Replay,
            ToolId::Scenarios,
            ToolId::CreateMock,
            ToolId::Share,
        ],
    ),
    ("Setup", &[ToolId::Workspaces, ToolId::Codecs]),
];

/// Search aliases (`LabPanel.tsx` `aliases`).
#[must_use]
pub fn tool_aliases(tool: ToolId) -> &'static str {
    match tool {
        ToolId::MapLocal => "mock file fixture",
        ToolId::MapRemote => "redirect proxy",
        ToolId::NetworkConditioner => "throttle latency bandwidth slow speed",
        ToolId::Sessions => "capture archive",
        ToolId::Journeys => "correlate search",
        ToolId::CustomFields => "extract JSONPath values",
        ToolId::Assertions => "validate checks",
        ToolId::Repeat => "loop requests",
        ToolId::SavedFilters => "views search",
        ToolId::Scenarios => "simulate SSE failure delay reconnect",
        ToolId::CreateMock => "mock fixture map local",
        ToolId::Share => "redact export",
        ToolId::Codecs => "decode encode encryption",
        ToolId::Workspaces => "configuration profiles",
        _ => "",
    }
}

/// Groups with their matching tools; empty groups are dropped.
#[must_use]
pub fn matching_groups(query: &str) -> Vec<(&'static str, Vec<ToolId>)> {
    TOOL_GROUPS
        .iter()
        .map(|(group, tools)| {
            let matched = tools
                .iter()
                .copied()
                .filter(|t| ui::matches_list_search(query, &[t.label(), group, tool_aliases(*t)]))
                .collect::<Vec<_>>();
            (*group, matched)
        })
        .filter(|(_, tools)| !tools.is_empty())
        .collect()
}

/// Which panel renders a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPanelKind {
    /// Traffic modification rules and network conditions.
    Traffic,
    /// Capture workflow panels (sessions, journeys, notes, etc.).
    Daily,
    /// Side-by-side capture/text diff viewer.
    Compare,
    /// Replay, scenarios, mock generator, share, workspaces, and codecs.
    Testing,
}

/// Maps a [`ToolId`] to the sub-panel responsible for rendering it.
#[must_use]
pub fn panel_kind(tool: ToolId) -> ToolPanelKind {
    match tool {
        ToolId::MapLocal
        | ToolId::MapRemote
        | ToolId::Rewrite
        | ToolId::Block
        | ToolId::NetworkConditioner => ToolPanelKind::Traffic,
        ToolId::Compare => ToolPanelKind::Compare,
        ToolId::Replay
        | ToolId::Scenarios
        | ToolId::CreateMock
        | ToolId::Share
        | ToolId::Workspaces
        | ToolId::Codecs => ToolPanelKind::Testing,
        _ => ToolPanelKind::Daily,
    }
}

/// Lucide icon per tool for navigation.
fn tool_icon(tool: ToolId) -> IconName {
    match tool {
        ToolId::MapLocal => IconName::FileInput,
        ToolId::MapRemote => IconName::ArrowLeftRight,
        ToolId::Rewrite => IconName::Pencil,
        ToolId::Block => IconName::Ban,
        ToolId::NetworkConditioner => IconName::Gauge,
        ToolId::Sessions => IconName::Archive,
        ToolId::Journeys => IconName::Route,
        ToolId::CustomFields => IconName::Tags,
        ToolId::Assertions => IconName::CircleCheck,
        ToolId::Repeat => IconName::Repeat,
        ToolId::SavedFilters => IconName::Bookmark,
        ToolId::Notes => IconName::StickyNote,
        ToolId::Compare => IconName::GitCompare,
        ToolId::Replay => IconName::Send,
        ToolId::Scenarios => IconName::FlaskConical,
        ToolId::CreateMock => IconName::PackagePlus,
        ToolId::Share => IconName::Share2,
        ToolId::Workspaces => IconName::Layers,
        ToolId::Codecs => IconName::Binary,
    }
}

/// Electron's `EmptyState`: a centered muted icon + label (`No rules`, `No saved sessions`, …).
pub(crate) fn tool_empty(
    glyph: IconName,
    label: impl Into<SharedString>,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(space::MD))
        .py(px(space::XXL))
        .text_size(px(typography::BASE))
        .text_color(p.muted.to_hsla())
        .child(ui::icon(glyph, 15.0, p.muted))
        .child(label.into())
}

/// Standalone Tools utility window hosting Traffic, Daily, Compare, and Testing sub-panels.
pub struct ToolsWindow {
    tool: ToolId,
    query: Entity<InputState>,
    traffic: Option<Entity<TrafficToolsPanel>>,
    daily: Option<Entity<DailyToolsPanel>>,
    compare: Option<Entity<ComparePanel>>,
    testing: Option<Entity<TestingToolsPanel>>,
    body_scroll: ScrollHandle,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ToolsWindow {
    /// Creates the Tools window and initializes the panel for `initial_tool` (or Compare).
    #[must_use]
    pub fn new(initial_tool: Option<ToolId>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = ui::input(window, cx, "Search tools…", "");
        let query_sub = cx.subscribe_in(
            &query,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. })
                    && let Some(first) = matching_groups(&ui::value_of(&this.query, cx))
                        .first()
                        .and_then(|(_, t)| t.first().copied())
                {
                    this.open_tool(first, window, cx);
                }
                cx.notify();
            },
        );
        let store_sub = cx.observe(&crate::store(cx), |_: &mut Self, _, cx| cx.notify());
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut this = Self {
            tool: initial_tool.unwrap_or(ToolId::Compare),
            query,
            traffic: None,
            daily: None,
            compare: None,
            testing: None,
            body_scroll: ScrollHandle::new(),
            focus,
            _subscriptions: vec![query_sub, store_sub],
        };
        let selected = crate::store(cx).read(cx).selection.focused_id.clone();
        let tool = this.tool;
        this.ensure_panel(tool, selected, window, cx);
        crate::set_focused_menu_role(MenuWindowRole::Tools, cx);
        this
    }

    /// Returns the currently selected tool tab.
    #[must_use]
    pub fn tool(&self) -> ToolId {
        self.tool
    }

    /// Route an existing Tools window (menu, palette, inspector "Compare…/Replay…/Share…").
    pub fn route(
        &mut self,
        tool: Option<ToolId>,
        record_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tool = tool.unwrap_or(self.tool);
        let created = self.ensure_panel(tool, record_id.clone(), window, cx);
        if let (Some(id), false) = (record_id, created) {
            match panel_kind(tool) {
                ToolPanelKind::Compare => {
                    if let Some(c) = &self.compare {
                        c.update(cx, |c, cx| c.set_left(id, cx));
                    }
                }
                ToolPanelKind::Testing => {
                    if let Some(t) = &self.testing {
                        t.update(cx, |t, cx| t.use_record(id, window, cx));
                    }
                }
                _ => {}
            }
        }
        self.open_tool(tool, window, cx);
    }

    /// Switches the active tool tab, reloading cached traffic rules when returning cleanly.
    pub fn open_tool(&mut self, tool: ToolId, window: &mut Window, cx: &mut Context<Self>) {
        let prev_kind = panel_kind(self.tool);
        let created = self.ensure_panel(tool, None, window, cx);
        self.tool = tool;
        match panel_kind(tool) {
            ToolPanelKind::Traffic => {
                if let Some(p) = &self.traffic {
                    p.update(cx, |p, cx| {
                        // Other tools (e.g. CreateMock / Workspaces) can add Map Local rules or
                        // mutate traffic config while Traffic is off-screen.
                        if !created && prev_kind != ToolPanelKind::Traffic && !p.is_dirty() {
                            p.reload(cx);
                        }
                        p.set_tool(tool, cx);
                    });
                }
            }
            ToolPanelKind::Daily => {
                if let Some(p) = &self.daily {
                    p.update(cx, |p, cx| p.set_tool(tool, cx));
                }
            }
            ToolPanelKind::Testing => {
                if let Some(p) = &self.testing {
                    p.update(cx, |p, cx| p.set_tool(tool, cx));
                }
            }
            ToolPanelKind::Compare => {}
        }
        cx.notify();
    }

    /// Unsaved drafts in any panel.
    #[must_use]
    pub fn is_dirty(&self, cx: &App) -> bool {
        self.traffic.as_ref().is_some_and(|p| p.read(cx).is_dirty())
            || self.daily.as_ref().is_some_and(|p| p.read(cx).is_dirty())
            || self.testing.as_ref().is_some_and(|p| p.read(cx).is_dirty())
    }

    /// Create the panel for `tool` if needed; returns whether it was created now.
    fn ensure_panel(
        &mut self,
        tool: ToolId,
        record_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match panel_kind(tool) {
            ToolPanelKind::Traffic if self.traffic.is_none() => {
                let body_scroll = self.body_scroll.clone();
                self.traffic = Some(cx.new(|cx| {
                    let mut panel = TrafficToolsPanel::new(tool, window, cx);
                    panel.set_parent_scroll(body_scroll);
                    panel
                }));
            }
            ToolPanelKind::Daily if self.daily.is_none() => {
                let body_scroll = self.body_scroll.clone();
                let panel = cx.new(|cx| {
                    let mut panel = DailyToolsPanel::new(tool, window, cx);
                    panel.set_parent_scroll(body_scroll);
                    panel
                });
                let sub = cx.subscribe_in(
                    &panel,
                    window,
                    |this: &mut Self, _, event: &DailyEvent, window, cx| match event {
                        DailyEvent::CompareArchived { record, .. } => {
                            let json = serde_json::to_string_pretty(record).unwrap_or_default();
                            this.ensure_panel(ToolId::Compare, None, window, cx);
                            if let Some(c) = &this.compare {
                                c.update(cx, |c, cx| c.set_right_custom(json, window, cx));
                            }
                            this.open_tool(ToolId::Compare, window, cx);
                        }
                    },
                );
                self._subscriptions.push(sub);
                self.daily = Some(panel);
            }
            ToolPanelKind::Compare if self.compare.is_none() => {
                let selected =
                    record_id.or_else(|| crate::store(cx).read(cx).selection.focused_id.clone());
                let body_scroll = self.body_scroll.clone();
                self.compare = Some(cx.new(|cx| {
                    let mut panel = ComparePanel::new(selected, window, cx);
                    panel.set_parent_scroll(body_scroll);
                    panel
                }));
            }
            ToolPanelKind::Testing if self.testing.is_none() => {
                let body_scroll = self.body_scroll.clone();
                let panel = cx.new(|cx| {
                    let mut panel = TestingToolsPanel::new(tool, record_id, window, cx);
                    panel.set_parent_scroll(body_scroll);
                    panel
                });
                let sub = cx.subscribe_in(
                    &panel,
                    window,
                    |this: &mut Self, _, event: &TestingEvent, window, cx| match event {
                        TestingEvent::Compare { left, right } => {
                            this.ensure_panel(ToolId::Compare, None, window, cx);
                            if let Some(c) = &this.compare {
                                let (left, right) = (left.clone(), right.clone());
                                c.update(cx, |c, cx| {
                                    c.set_left(left, cx);
                                    c.right = compare_diff::CompareSource::Capture(right);
                                    c.compare(cx);
                                });
                            }
                            this.open_tool(ToolId::Compare, window, cx);
                        }
                        TestingEvent::OpenTool(tool) => this.open_tool(*tool, window, cx),
                    },
                );
                self._subscriptions.push(sub);
                self.testing = Some(panel);
            }
            _ => return false,
        }
        true
    }

    fn render_nav(&self, compact: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let query = ui::value_of(&self.query, cx);
        let groups = matching_groups(&query);
        let matches: usize = groups.iter().map(|(_, t)| t.len()).sum();
        let mut nav = div()
            .id("tools-nav")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(space::XXS));
        for (index, (group, tools)) in groups.iter().enumerate() {
            // `lab.css:202`: 10px/700 uppercase group headings; every group after the first sits
            // under a hairline divider.
            nav = nav.child(
                div()
                    .mt(px(space::MD))
                    .mb(px(space::XXS))
                    .px(px(space::MD))
                    .when(index > 0, |d| {
                        d.pt(px(space::LG))
                            .border_t_1()
                            .border_color(p.line.to_hsla())
                    })
                    .text_size(px(10.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(p.muted.to_hsla())
                    .whitespace_nowrap()
                    .child(SharedString::from(group.to_uppercase())),
            );
            for tool in tools.iter().copied() {
                let selected = tool == self.tool;
                nav =
                    nav.child(
                        div()
                            .id(SharedString::from(format!("tool-{}", tool.label())))
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .h(px(metrics::NAV_ROW_MIN_HEIGHT))
                            .flex_none()
                            .px(px(space::MD))
                            .rounded(px(radii::BUTTON))
                            .cursor_pointer()
                            .text_size(px(typography::TOOLBAR_LABEL))
                            .when(selected, |d| {
                                d.bg(p.selection.to_hsla())
                                    .text_color(p.selection_text.to_hsla())
                                    .font_weight(FontWeight::MEDIUM)
                            })
                            .when(!selected, |d| d.hover(|s| s.bg(p.hover.to_hsla())))
                            .child(
                                div()
                                    .w(px(16.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(ui::icon(
                                        tool_icon(tool),
                                        14.0,
                                        if selected { p.selection_icon } else { p.muted },
                                    )),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(tool.label()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_tool(tool, window, cx)
                            })),
                    );
            }
        }
        if matches == 0 {
            nav = nav.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(space::SM))
                    .py(px(space::XXL))
                    .px(px(space::MD))
                    .text_center()
                    .child(ui::icon(IconName::Search, 16.0, p.muted))
                    .child(ui::muted(format!("No tools match “{}”.", query.trim()), &p))
                    .child(
                        Button::new("tools-clear-search")
                            .label("Clear search")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                ui::set_input(&this.query, "", window, cx);
                                cx.notify();
                            })),
                    ),
            );
        }
        let total: usize = TOOL_GROUPS.iter().map(|(_, t)| t.len()).sum();
        div()
            .w(px(if compact {
                metrics::TOOLS_NAV_WIDTH_COMPACT
            } else {
                metrics::TOOLS_NAV_WIDTH
            }))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .p(px(space::MD))
            .border_r_1()
            .border_color(p.line.to_hsla())
            .bg(p.sidebar.to_hsla())
            .child(
                div()
                    .key_context(contexts::LIST_SEARCH)
                    .on_action(cx.listener(|this, _: &ClearListSearch, window, cx| {
                        ui::set_input(&this.query, "", window, cx);
                        cx.notify();
                    }))
                    .child(Input::new(&self.query)),
            )
            .when(!query.trim().is_empty(), |d| {
                d.child(ui::muted(format!("{matches} of {total}"), &p))
            })
            .child(nav)
            .into_any_element()
    }
}

impl Render for ToolsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let compact = window.viewport_size().width <= px(760.0);
        let body: AnyElement = match panel_kind(self.tool) {
            ToolPanelKind::Traffic => self.traffic.clone().map(|e| e.into_any_element()),
            ToolPanelKind::Daily => self.daily.clone().map(|e| e.into_any_element()),
            ToolPanelKind::Compare => self.compare.clone().map(|e| e.into_any_element()),
            ToolPanelKind::Testing => self.testing.clone().map(|e| e.into_any_element()),
        }
        .unwrap_or_else(|| ui::muted("Connecting to Streamglass…", &p).into_any_element());
        let connected = crate::store(cx).read(cx).connected;
        let tool_key = self.tool.label();
        components::window_drag_root(div())
            .key_context(contexts::LIST_SEARCH_HOST)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &FocusListSearch, window, cx| {
                this.query.update(cx, |s, cx| s.focus(window, cx));
            }))
            .on_action(cx.listener(|_, _: &CloseAuxWindow, window, cx| {
                components::close_current_window(window, cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(p.bg.to_hsla())
            .text_color(p.text.to_hsla())
            .text_size(px(typography::BASE))
            .children(toasts::update_banner("tools-update", cx))
            .child(components::aux_window_header("Tools", &p))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .child(self.render_nav(compact, cx))
                    .child(
                        div()
                            .id("tools-body")
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_y_scroll()
                            .track_scroll(&self.body_scroll)
                            .p(px(space::XL))
                            .when(!connected, |d| {
                                d.child(ui::muted("Connecting to Streamglass…", &p))
                            })
                            // Switching tools restarts a short reduced-motion-safe fade/slide.
                            .child(components::motion::fade_slide_up(
                                div().w_full().min_w(px(0.0)).flex().flex_col().child(body),
                                SharedString::from(format!("tools-body-{tool_key}")),
                                6.0,
                                motion::DIALOG_IN_MS,
                            )),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .justify_end()
                    .px(px(space::XL))
                    .py(px(space::MD))
                    .border_t_1()
                    .border_color(p.line.to_hsla())
                    .bg(p.sidebar.to_hsla())
                    .child(components::close_button(
                        "tools-close",
                        "Close",
                        |_, window, cx| components::close_current_window(window, cx),
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_cover_every_tool_once_and_exclude_agent() {
        let all: Vec<ToolId> = TOOL_GROUPS
            .iter()
            .flat_map(|(_, t)| t.iter().copied())
            .collect();
        assert_eq!(all.len(), ToolId::ALL.len());
        for tool in ToolId::ALL {
            assert_eq!(all.iter().filter(|t| **t == tool).count(), 1, "{tool:?}");
            let group = TOOL_GROUPS
                .iter()
                .find(|(_, t)| t.contains(&tool))
                .unwrap()
                .0;
            assert_eq!(group, tool.group(), "{tool:?}");
        }
        assert_eq!(
            TOOL_GROUPS.map(|g| g.0),
            ["Traffic", "Daily work", "Testing", "Setup"]
        );
        assert!(
            matching_groups("mcp").is_empty(),
            "Agent (MCP) lives in Settings"
        );
    }

    #[test]
    fn search_matches_names_groups_and_aliases() {
        let flat = |q: &str| {
            matching_groups(q)
                .into_iter()
                .flat_map(|(_, t)| t)
                .collect::<Vec<_>>()
        };
        assert_eq!(flat("throttle"), vec![ToolId::NetworkConditioner]);
        assert_eq!(flat("decode"), vec![ToolId::Codecs]);
        assert!(
            flat("mock").contains(&ToolId::MapLocal) && flat("mock").contains(&ToolId::CreateMock)
        );
        assert_eq!(flat("setup"), vec![ToolId::Workspaces, ToolId::Codecs]);
        assert_eq!(flat("").len(), 19);
        assert!(flat("zzz").is_empty());
    }

    #[test]
    fn panels_route_by_tool() {
        assert_eq!(panel_kind(ToolId::Block), ToolPanelKind::Traffic);
        assert_eq!(panel_kind(ToolId::Notes), ToolPanelKind::Daily);
        assert_eq!(panel_kind(ToolId::Compare), ToolPanelKind::Compare);
        assert_eq!(panel_kind(ToolId::Codecs), ToolPanelKind::Testing);
    }
}
