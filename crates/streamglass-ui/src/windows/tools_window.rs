//! Tools window (`LabPanel.tsx` standalone, 1100×…, spec §3.E).
//!
//! A `196px | 1fr` layout (160px below 760px): a "Search tools…" list search and the grouped
//! tool navigation (Traffic, Daily work, Testing, Setup), then the selected tool's panel. Agent
//! (MCP) lives in Settings, not here. Panels are created on first use and kept, so drafts
//! survive switching tools. The update banner also renders here (it is reachable from the main
//! window too, see [`crate::overlays::toasts`]).

use std::cell::Cell;
use std::collections::VecDeque;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, PromptLevel, Render,
    Role, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, div, point,
};

use super::compare_diff::ComparePanel;
use super::daily_tools::{DailyEvent, DailyToolsPanel};
use super::testing_tools::{TestingEvent, TestingToolsPanel};
use super::traffic_tools::TrafficToolsPanel;
use super::{compare_diff, ui};
use crate::actions::{ClearListSearch, CloseAuxWindow, FocusListSearch, contexts};
use crate::bridge::ToolId;
use crate::components;
use crate::components::TooltipText as _;
use crate::components::text_field;
use crate::menu::MenuWindowRole;
use crate::overlays::toasts;
use crate::theme::{StreamglassPalette, metrics, motion, radii, space, typography};
use crate::window_manager::{self, CloseReason};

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

/// Index of `tool`'s row among the nav's children, counting each group's heading as one child.
fn nav_child_index(groups: &[(&'static str, Vec<ToolId>)], tool: ToolId) -> Option<usize> {
    let mut before = 0;
    for (_, tools) in groups {
        if let Some(at) = tools.iter().position(|t| *t == tool) {
            return Some(before + 1 + at);
        }
        before += 1 + tools.len();
    }
    None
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
        .text_center()
        .text_size(px(typography::BASE))
        .text_color(p.muted.to_hsla())
        .child(ui::icon(glyph, 15.0, p.muted))
        .child(label.into())
}

/// Bordered empty state of a Tools list: icon, title, one-line explanation and an optional
/// primary action. Text is centered so a wrapped line stays under the title.
pub(crate) fn tool_empty_card(
    glyph: IconName,
    title: &'static str,
    body: &'static str,
    action: Option<AnyElement>,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(space::MD))
        .p(px(space::XXXL))
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(p.line_subtle.to_hsla())
        .bg(p.panel.to_hsla())
        .text_center()
        .child(ui::icon(glyph, 24.0, p.muted))
        .child(
            div()
                .text_size(px(typography::CONFIRM_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text.to_hsla())
                .child(title),
        )
        .child(
            div()
                .max_w(px(360.0))
                .text_size(px(typography::BASE))
                .text_color(p.muted.to_hsla())
                .child(body),
        )
        .children(action.map(|a| div().pt(px(space::XS)).child(a)))
}

/// Return the next tool when navigating a flat list with `delta` (wrapping).
#[must_use]
pub fn step_tool(tools: &[ToolId], current: ToolId, delta: isize) -> Option<ToolId> {
    if tools.is_empty() {
        return None;
    }
    let idx = tools.iter().position(|t| *t == current).unwrap_or(0);
    let len = tools.len() as isize;
    let next = (idx as isize + delta).rem_euclid(len) as usize;
    tools.get(next).copied()
}

/// One group of unsaved edits that is saved together when the window closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseSave {
    Traffic,
    DailySettings,
    Note,
    Scenarios,
    Codec,
}

impl CloseSave {
    fn label(self) -> &'static str {
        match self {
            Self::Traffic => "Traffic rules",
            Self::DailySettings => "Daily tools",
            Self::Note => "Notes",
            Self::Scenarios => "Scenarios",
            Self::Codec => "Codecs",
        }
    }
}

/// Saving in progress before a close.
struct ClosingSave {
    reason: CloseReason,
    remaining: VecDeque<CloseSave>,
    current: Option<CloseSave>,
    _watch: Vec<Subscription>,
}

struct ClosePrompt {
    title: &'static str,
    detail: String,
    answers: &'static [&'static str],
}

/// Wording and buttons of the unsaved-changes prompt. Replay edits have nowhere to be saved, so
/// Save is offered only when something else is unsaved.
fn close_prompt(unsaved: &[CloseSave], replay: bool) -> ClosePrompt {
    if unsaved.is_empty() {
        return ClosePrompt {
            title: "Discard replay edits?",
            detail: "Edits to replay requests can't be saved and will be lost.".into(),
            // Cancel first, so Return does not discard.
            answers: &["Cancel", "Discard"],
        };
    }
    let areas: Vec<&str> = unsaved.iter().map(|s| s.label()).collect();
    let mut detail = format!(
        "Your edits in {} will be lost if you don't save.",
        areas.join(", ")
    );
    if replay {
        detail.push_str(" Edits to replay requests can't be saved and are lost either way.");
    }
    ClosePrompt {
        title: "Save changes in Tools?",
        detail,
        answers: &["Save", "Discard", "Cancel"],
    }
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
    nav_scroll: ScrollHandle,
    /// The selected tool changed, so the next render scrolls its nav row fully into view.
    reveal_nav: Cell<bool>,
    nav_focus: FocusHandle,
    focus: FocusHandle,
    close_prompt_open: bool,
    closing: Option<ClosingSave>,
    _subscriptions: Vec<Subscription>,
}

impl ToolsWindow {
    /// Creates the Tools window and initializes the panel for `initial_tool` (or Compare).
    #[must_use]
    pub fn new(initial_tool: Option<ToolId>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = ui::input(window, cx, "Search tools", "");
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
        let nav_focus = cx.focus_handle().tab_stop(true);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let view = cx.entity().downgrade();
        window_manager::register_close_guard(
            window.window_handle(),
            move |reason, window, cx| {
                view.upgrade().is_none_or(|v| {
                    v.update(cx, |v, cx| v.confirm_close_if_dirty(reason, window, cx))
                })
            },
            cx,
        );
        let mut this = Self {
            tool: initial_tool.unwrap_or(ToolId::Compare),
            query,
            traffic: None,
            daily: None,
            compare: None,
            testing: None,
            body_scroll: ScrollHandle::new(),
            nav_scroll: ScrollHandle::new(),
            reveal_nav: Cell::new(true),
            nav_focus,
            focus,
            close_prompt_open: false,
            closing: None,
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
        let changed = tool != self.tool;
        let created = self.ensure_panel(tool, None, window, cx);
        self.tool = tool;
        // Also when unchanged: clicking a half-visible selected row should still reveal it.
        self.reveal_nav.set(true);
        if changed {
            self.body_scroll
                .set_offset(point(gpui_kit::px(0.0), gpui_kit::px(0.0)));
        }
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
        !self.unsaved(cx).is_empty() || self.is_tool_dirty(ToolId::Replay, cx)
    }

    /// Unsaved edits that can be saved, in the order they are saved on close.
    fn unsaved(&self, cx: &App) -> Vec<CloseSave> {
        [
            CloseSave::Traffic,
            CloseSave::DailySettings,
            CloseSave::Note,
            CloseSave::Scenarios,
            CloseSave::Codec,
        ]
        .into_iter()
        .filter(|step| self.unsaved_tool(*step, cx).is_some())
        .collect()
    }

    /// The tool to show for `step`, or `None` when it has nothing to save.
    fn unsaved_tool(&self, step: CloseSave, cx: &App) -> Option<ToolId> {
        match step {
            CloseSave::Traffic => {
                let p = self.traffic.as_ref()?.read(cx);
                p.is_dirty()
                    .then(|| p.unsaved_tool().unwrap_or(ToolId::MapLocal))
            }
            CloseSave::DailySettings => self.daily.as_ref()?.read(cx).unsaved_config_tool(cx),
            CloseSave::Note => self
                .daily
                .as_ref()?
                .read(cx)
                .has_unsaved_note()
                .then_some(ToolId::Notes),
            CloseSave::Scenarios => self
                .is_tool_dirty(ToolId::Scenarios, cx)
                .then_some(ToolId::Scenarios),
            CloseSave::Codec => self
                .is_tool_dirty(ToolId::Codecs, cx)
                .then_some(ToolId::Codecs),
        }
    }

    fn is_tool_dirty(&self, tool: ToolId, cx: &App) -> bool {
        match panel_kind(tool) {
            ToolPanelKind::Traffic => self
                .traffic
                .as_ref()
                .is_some_and(|p| p.read(cx).is_tool_dirty(tool)),
            ToolPanelKind::Daily => self
                .daily
                .as_ref()
                .is_some_and(|p| p.read(cx).is_tool_dirty(tool)),
            ToolPanelKind::Testing => self
                .testing
                .as_ref()
                .is_some_and(|p| p.read(cx).is_tool_dirty(tool)),
            ToolPanelKind::Compare => false,
        }
    }

    fn confirm_close_if_dirty(
        &mut self,
        reason: CloseReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.close_prompt_open || self.closing.is_some() {
            return false;
        }
        let unsaved = self.unsaved(cx);
        let replay = self.is_tool_dirty(ToolId::Replay, cx);
        if unsaved.is_empty() && !replay {
            return true;
        }
        self.close_prompt_open = true;
        let prompt = close_prompt(&unsaved, replay);
        let receiver = window.prompt(
            PromptLevel::Warning,
            prompt.title,
            Some(&prompt.detail),
            prompt.answers,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let choice = receiver
                .await
                .ok()
                .and_then(|ix| prompt.answers.get(ix).copied());
            let _ = this.update_in(cx, |this, window, cx| {
                this.close_prompt_open = false;
                match choice {
                    Some("Save") => this.save_and_close(unsaved, reason, window, cx),
                    Some("Discard") => this.discard_and_close(reason, window, cx),
                    _ => {
                        if reason == CloseReason::Quit {
                            window_manager::cancel_quit(cx);
                        }
                    }
                }
            });
        })
        .detach();
        false
    }

    fn discard_and_close(
        &mut self,
        reason: CloseReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window_manager::quits_app(reason, cx) {
            // Another window can still cancel the quit, so keep the drafts.
            window_manager::approve_quit_discard(window, cx);
        } else {
            if let Some(p) = &self.traffic {
                p.update(cx, |p, cx| p.discard_draft(cx));
            }
            if let Some(p) = &self.daily {
                p.update(cx, |p, cx| p.discard_draft(window, cx));
            }
            if let Some(p) = &self.testing {
                p.update(cx, |p, cx| p.discard_drafts(window, cx));
            }
        }
        window_manager::resume_close(reason, window, cx);
    }

    /// Save each unsaved area in turn, then close. Any failure keeps the window open on the tool
    /// that could not be saved, with its error.
    fn save_and_close(
        &mut self,
        steps: Vec<CloseSave>,
        reason: CloseReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut watch = Vec::new();
        if let Some(p) = &self.traffic {
            watch.push(cx.observe_in(p, window, |this, _, window, cx| {
                this.continue_close_save(window, cx)
            }));
        }
        if let Some(p) = &self.daily {
            watch.push(cx.observe_in(p, window, |this, _, window, cx| {
                this.continue_close_save(window, cx)
            }));
        }
        if let Some(p) = &self.testing {
            watch.push(cx.observe_in(p, window, |this, _, window, cx| {
                this.continue_close_save(window, cx)
            }));
        }
        self.closing = Some(ClosingSave {
            reason,
            remaining: steps.into(),
            current: None,
            _watch: watch,
        });
        self.continue_close_save(window, cx);
    }

    fn continue_close_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let busy = self.traffic.as_ref().is_some_and(|p| p.read(cx).is_busy())
            || self.daily.as_ref().is_some_and(|p| p.read(cx).is_busy())
            || self.testing.as_ref().is_some_and(|p| p.read(cx).is_busy());
        if busy {
            return;
        }
        loop {
            let Some(closing) = self.closing.as_mut() else {
                return;
            };
            let reason = closing.reason;
            let finished = closing.current.take();
            let next = closing.remaining.pop_front();
            if finished.is_some_and(|step| self.unsaved_tool(step, cx).is_some()) {
                self.abort_close_save(reason, cx);
                return;
            }
            let Some(step) = next else {
                self.closing = None;
                // Only replay edits can be left; the prompt said they are not kept.
                self.discard_and_close(reason, window, cx);
                return;
            };
            let Some(tool) = self.unsaved_tool(step, cx) else {
                continue;
            };
            // Show the tool first: switching clears its error, and a failure must stay visible.
            self.open_tool(tool, window, cx);
            if let Some(closing) = self.closing.as_mut() {
                closing.current = Some(step);
            }
            if !self.start_close_save(step, cx) {
                self.abort_close_save(reason, cx);
            }
            return;
        }
    }

    fn start_close_save(&mut self, step: CloseSave, cx: &mut Context<Self>) -> bool {
        match step {
            CloseSave::Traffic => self
                .traffic
                .as_ref()
                .is_some_and(|p| p.update(cx, |p, cx| p.save_on_close(cx))),
            CloseSave::DailySettings => self
                .daily
                .as_ref()
                .is_some_and(|p| p.update(cx, |p, cx| p.save_config_on_close(cx))),
            CloseSave::Note => self
                .daily
                .as_ref()
                .is_some_and(|p| p.update(cx, |p, cx| p.save_note_on_close(cx))),
            CloseSave::Scenarios => self
                .testing
                .as_ref()
                .is_some_and(|p| p.update(cx, |p, cx| p.save_scenarios_on_close(cx))),
            CloseSave::Codec => self
                .testing
                .as_ref()
                .is_some_and(|p| p.update(cx, |p, cx| p.save_codec_on_close(cx))),
        }
    }

    fn abort_close_save(&mut self, reason: CloseReason, cx: &mut Context<Self>) {
        self.closing = None;
        if reason == CloseReason::Quit {
            window_manager::cancel_quit(cx);
        }
        cx.notify();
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
                    panel.set_external_footer(true);
                    panel
                }));
            }
            ToolPanelKind::Daily if self.daily.is_none() => {
                let body_scroll = self.body_scroll.clone();
                let panel = cx.new(|cx| {
                    let mut panel = DailyToolsPanel::new(tool, window, cx);
                    panel.set_parent_scroll(body_scroll);
                    panel.set_external_footer(true);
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
                    panel.set_external_footer(true);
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
        let flat_tools: Vec<ToolId> = groups.iter().flat_map(|(_, t)| t.iter().copied()).collect();
        let matches = flat_tools.len();
        let (first_tool, last_tool) = (flat_tools.first().copied(), flat_tools.last().copied());
        let nav_ring = components::primitives::focus_ring_inset_shadow(&p);
        let mut nav = div()
            .id("tools-nav")
            .track_focus(&self.nav_focus)
            .role(Role::TabList)
            .aria_label("Tools")
            .focus_visible(move |s| s.shadow(nav_ring.clone()))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                let next = match event.keystroke.key.as_str() {
                    "down" => step_tool(&flat_tools, this.tool, 1),
                    "up" => step_tool(&flat_tools, this.tool, -1),
                    "home" => flat_tools.first().copied(),
                    "end" => flat_tools.last().copied(),
                    _ => None,
                };
                if let Some(target) = next {
                    this.open_tool(target, window, cx);
                    cx.stop_propagation();
                }
            }))
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .track_scroll(&self.nav_scroll)
            // Inside the scroll area, so rows run to the footer edge and the last one ends with a gap.
            .pb(px(space::MD))
            .flex()
            .flex_col()
            .gap(px(space::XXS));
        if self.reveal_nav.take()
            && let Some(row) = nav_child_index(&groups, self.tool)
        {
            if first_tool == Some(self.tool) {
                // Keep the first group's heading in view too.
                self.nav_scroll.scroll_to_item(0);
            } else if last_tool == Some(self.tool) {
                self.nav_scroll.scroll_to_bottom();
            } else {
                self.nav_scroll.scroll_to_item(row);
            }
        }
        for (index, (group, tools)) in groups.iter().enumerate() {
            nav = nav.child(
                div()
                    .flex_none()
                    .mb(px(space::XXS))
                    .px(px(space::MD))
                    // Padding, not margin: GPUI measures scroll height from the first child's top
                    // edge, so a top margin there would make the end of the list unreachable.
                    .when(index == 0, |d| d.pt(px(space::MD)))
                    .when(index > 0, |d| {
                        d.mt(px(space::MD))
                            .pt(px(space::LG))
                            .border_t_1()
                            .border_color(p.line.to_hsla())
                    })
                    .child(ui::h3(*group, &p).whitespace_nowrap()),
            );
            for tool in tools.iter().copied() {
                let selected = tool == self.tool;
                let dirty = self.is_tool_dirty(tool, cx);
                nav =
                    nav.child(
                        div()
                            .id(SharedString::from(format!("tool-{}", tool.label())))
                            .role(Role::Tab)
                            .aria_selected(selected)
                            .aria_label(tool.label())
                            .when(compact, |d| d.tooltip_text(tool.label()))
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
                            .when(!selected, |d| {
                                d.text_color(p.text_secondary.to_hsla())
                                    .hover(|s| s.bg(p.hover.to_hsla()).text_color(p.text.to_hsla()))
                            })
                            .child(
                                div()
                                    .w(px(16.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(ui::icon(
                                        tool_icon(tool),
                                        metrics::ICON_MD,
                                        if selected { p.selection_icon } else { p.muted },
                                    )),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(tool.label()))
                            .when(dirty, |d| {
                                d.child(
                                    div()
                                        .flex_none()
                                        .size(px(6.0))
                                        .rounded_full()
                                        .bg(p.q_warn.to_hsla()),
                                )
                            })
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
                    .child(ui::icon(IconName::Search, metrics::ICON_LG, p.muted))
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
        let search_input = text_field(&self.query, &p).when(!query.trim().is_empty(), |input| {
            input.suffix(
                div()
                    .text_size(px(typography::H3))
                    .text_color(p.muted.to_hsla())
                    .whitespace_nowrap()
                    .child(format!("{matches}/{total}")),
            )
        });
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
            .px(px(space::MD))
            .pt(px(space::MD))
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
                    .child(search_input),
            )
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
        .unwrap_or_else(|| ui::muted("Connecting to Streamglass", &p).into_any_element());
        let panel_footer: Option<AnyElement> = match panel_kind(self.tool) {
            ToolPanelKind::Traffic => self
                .traffic
                .as_ref()
                .and_then(|panel| panel.update(cx, |panel, cx| panel.render_footer(cx))),
            ToolPanelKind::Daily => self
                .daily
                .as_ref()
                .and_then(|panel| panel.update(cx, |panel, cx| panel.render_footer(cx))),
            ToolPanelKind::Testing => self
                .testing
                .as_ref()
                .and_then(|panel| panel.update(cx, |panel, cx| panel.render_footer(cx))),
            ToolPanelKind::Compare => None,
        };
        let connected = crate::store(cx).read(cx).connected;
        let tool_key = self.tool.label();
        let mut footer = components::WindowFooter::new(&p);
        if let Some(leading) = panel_footer {
            footer = footer.leading(leading);
        }
        footer = footer.child(components::close_button(
            "tools-close",
            "Close",
            |_, window, cx| components::close_current_window(window, cx),
        ));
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
            .child(components::aux_window_header("Tools", &p))
            // Below the header: the top strip belongs to the window buttons.
            .children(toasts::update_banner("tools-update", cx))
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
                                d.child(ui::muted("Connecting to Streamglass", &p))
                            })
                            .child(components::motion::fade_in(
                                div().w_full().min_w(px(0.0)).flex().flex_col().child(body),
                                SharedString::from(format!("tools-body-{tool_key}")),
                                motion::CONTENT_SWAP_MS,
                            )),
                    ),
            )
            .child(footer)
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

    #[test]
    fn nav_child_index_counts_group_headings() {
        let all = matching_groups("");
        assert_eq!(nav_child_index(&all, ToolId::MapLocal), Some(1));
        assert_eq!(nav_child_index(&all, ToolId::Sessions), Some(7));
        let rows: usize = all.iter().map(|(_, tools)| 1 + tools.len()).sum();
        assert_eq!(nav_child_index(&all, ToolId::Codecs), Some(rows - 1));
        assert_eq!(nav_child_index(&[], ToolId::Codecs), None);
    }

    #[test]
    fn step_tool_wraps_and_handles_empty() {
        let tools = [ToolId::MapLocal, ToolId::MapRemote, ToolId::Rewrite];
        assert_eq!(step_tool(&[], ToolId::MapLocal, 1), None);
        assert_eq!(
            step_tool(&tools, ToolId::MapLocal, 1),
            Some(ToolId::MapRemote)
        );
        assert_eq!(
            step_tool(&tools, ToolId::MapLocal, -1),
            Some(ToolId::Rewrite)
        );
        assert_eq!(
            step_tool(&tools, ToolId::Rewrite, 1),
            Some(ToolId::MapLocal)
        );
    }
}
