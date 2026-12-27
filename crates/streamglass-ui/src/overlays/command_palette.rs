//! Command palette (`CommandPalette.tsx`, `command-match.mjs`, `command-palette.css`, spec §3.J).
//!
//! ⌘K opens a 560px dialog at 14vh with a 42px "Command…" input. Subsequence fuzzy matching
//! (title matches beat keyword matches); with no query, the 6 most recent commands come first
//! (persisted in `UiPreferences::palette_recent`). ↑/↓ cycle, Enter runs after closing, mouse
//! move sets the active row, click runs. "Settings: Agent (MCP)" opens Settings ▸ Agent.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::zoom::px;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action, Animation, AnimationExt as _, AnyElement, App, Context, Div, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
    ease_out_quint,
};

use crate::actions::{self, contexts};
use crate::bridge::{SettingsSection, SetupPage, ToolId, UtilityWindowRoute};
use crate::components::{
    GlassLayer, GlassRadius, GlassSpec, GlassStyle, TooltipText as _, glass, glass_capsule,
    glass_scope_begin, glass_scope_sweep,
};
use crate::state::ActiveOverlay;
use crate::theme::{ThemeMode, metrics, motion, radii, space, typography};
use crate::windows::{daily_tools, ui};

/// Recent commands kept (`pushRecent` limit).
pub const RECENT_LIMIT: usize = crate::prefs::PALETTE_RECENT_LIMIT;

/// Action executed when a palette command is chosen.
pub enum CommandRun {
    Route(UtilityWindowRoute),
    Action(Box<dyn Action>),
    Overlay(ActiveOverlay),
    ToggleTheme,
    ToggleSidebarPin,
    ApplyView(String),
    FilterDevice(String),
}

impl Clone for CommandRun {
    fn clone(&self) -> Self {
        match self {
            Self::Route(r) => Self::Route(r.clone()),
            Self::Action(a) => Self::Action(a.boxed_clone()),
            Self::Overlay(o) => Self::Overlay(o.clone()),
            Self::ToggleTheme => Self::ToggleTheme,
            Self::ToggleSidebarPin => Self::ToggleSidebarPin,
            Self::ApplyView(id) => Self::ApplyView(id.clone()),
            Self::FilterDevice(id) => Self::FilterDevice(id.clone()),
        }
    }
}

/// Entry displayed and executed by [`CommandPalette`].
#[derive(Clone)]
pub struct PaletteCommand {
    pub id: String,
    pub title: String,
    pub group: &'static str,
    pub keywords: &'static str,
    pub shortcut: Option<&'static str>,
    pub run: CommandRun,
}

/// Stable command id of a tool (`CommandPalette.tsx` `tools`), persisted as recents.
#[must_use]
pub fn tool_command_id(tool: ToolId) -> &'static str {
    match tool {
        ToolId::MapLocal => "map-local",
        ToolId::MapRemote => "map-remote",
        ToolId::Rewrite => "rewrite-rules",
        ToolId::Block => "block-rules",
        ToolId::NetworkConditioner => "network-profile",
        ToolId::Sessions => "daily-sessions",
        ToolId::Journeys => "daily-journeys",
        ToolId::CustomFields => "daily-fields",
        ToolId::Assertions => "daily-assertions",
        ToolId::Repeat => "daily-repeat",
        ToolId::SavedFilters => "daily-views",
        ToolId::Notes => "daily-notes",
        ToolId::Compare => "lab-compare",
        ToolId::Replay => "lab-replay",
        ToolId::Scenarios => "lab-scenarios",
        ToolId::CreateMock => "lab-fixture",
        ToolId::Share => "lab-share",
        ToolId::Workspaces => "lab-workspaces",
        ToolId::Codecs => "lab-codecs",
    }
}

fn shortcut_for(id: &str) -> Option<&'static str> {
    Some(match id {
        "settings" => "⌘,",
        "connect-device" => "⇧⌘D",
        "daily-sessions" => "⇧⌘S",
        "breakpoints" => "⇧⌘B",
        "proxy-toggle" => "⇧⌘K",
        "capture-toggle" => "⇧⌘P",
        "clear-all" => "⌘L",
        "lab-replay" => "⌘R",
        "toggle-inspector" => "⌥⌘I",
        "detach-inspector" => "⇧⌘I",
        "sidebar-pin" => "⌥⌘S",
        "focus-search" => "⌘F",
        "shortcut-sheet" => "⌘/",
        _ => return None,
    })
}

/// Live state the command titles and dynamic entries depend on.
#[derive(Debug, Clone, Default)]
pub struct PaletteContext {
    pub dark: bool,
    pub sidebar_pinned: bool,
    pub paused: bool,
    pub proxy_running: bool,
    pub saved_views: Vec<(String, String)>,
    pub devices: Vec<(String, String)>,
}

impl PaletteContext {
    /// Captures current palette-relevant state from [`crate::state::AppStore`].
    #[must_use]
    pub fn from_store(cx: &App) -> Self {
        let store = crate::store(cx);
        let s = store.read(cx);
        Self {
            dark: s.prefs.theme == ThemeMode::Dark,
            sidebar_pinned: s.prefs.sidebar_pinned,
            paused: s.snapshot.settings.settings.capture_paused,
            proxy_running: s.snapshot.settings.proxy_running,
            saved_views: s
                .snapshot
                .saved_filters
                .iter()
                .map(|v| (v.id.clone(), v.name.clone()))
                .collect(),
            devices: s
                .devices()
                .into_iter()
                .map(|d| {
                    (
                        d.id.clone(),
                        d.name
                            .clone()
                            .unwrap_or_else(|| s.device_display_name(&d.id)),
                    )
                })
                .collect(),
        }
    }
}

/// Builds every command in reference display order for `context`.
#[must_use]
pub fn build_commands(context: &PaletteContext) -> Vec<PaletteCommand> {
    let cmd =
        |id: &str, title: String, group: &'static str, keywords: &'static str, run: CommandRun| {
            PaletteCommand {
                shortcut: shortcut_for(id),
                id: id.to_string(),
                title,
                group,
                keywords,
                run,
            }
        };
    let route = CommandRun::Route;
    let mut out: Vec<PaletteCommand> = ToolId::ALL
        .iter()
        .map(|t| {
            cmd(
                tool_command_id(*t),
                format!("Tools: {}", t.label()),
                "Tools",
                "tools open tab",
                route(UtilityWindowRoute::Tools {
                    tool: Some(*t),
                    record_id: None,
                }),
            )
        })
        .collect();
    out.extend([
        cmd(
            "breakpoints",
            "Breakpoint rules".into(),
            "Rules",
            "intercept pause",
            route(UtilityWindowRoute::Breakpoints { record_id: None }),
        ),
        cmd(
            "paused-breakpoints",
            "Paused breakpoints".into(),
            "Rules",
            "held queue pending",
            route(UtilityWindowRoute::Paused {
                token: None,
                automatic: false,
            }),
        ),
        cmd(
            "scripts",
            "JavaScript rules".into(),
            "Rules",
            "script hook",
            route(UtilityWindowRoute::Scripts { record_id: None }),
        ),
        cmd(
            "settings",
            "Settings".into(),
            "General",
            "preferences proxy port tls storage export",
            route(UtilityWindowRoute::Settings { section: None }),
        ),
        cmd(
            "agent-settings",
            "Settings: Agent (MCP)".into(),
            "General",
            "ai assistant integration server token",
            route(UtilityWindowRoute::Settings {
                section: Some(SettingsSection::Agent),
            }),
        ),
        cmd(
            "connect-device",
            "Connect device".into(),
            "General",
            "add pair",
            route(UtilityWindowRoute::ConnectDevice { page: None }),
        ),
    ]);
    for (id, name, page) in [
        ("setup-macos", "This Mac", SetupPage::Mac),
        (
            "setup-ios-simulator",
            "iOS Simulator",
            SetupPage::IosSimulator,
        ),
        ("setup-ios-device", "iOS Device", SetupPage::IosDevice),
        (
            "setup-android-emulator",
            "Android Emulator",
            SetupPage::AndroidEmulator,
        ),
        (
            "setup-android-device",
            "Android Device",
            SetupPage::AndroidDevice,
        ),
    ] {
        out.push(cmd(
            id,
            format!("Set up {name}"),
            "Setup",
            "certificate install",
            route(UtilityWindowRoute::ConnectDevice { page: Some(page) }),
        ));
    }
    out.extend([
        cmd(
            "proxy-toggle",
            if context.proxy_running {
                "Stop proxy"
            } else {
                "Start proxy"
            }
            .into(),
            "Capture",
            "server",
            CommandRun::Action(Box::new(actions::ToggleProxy)),
        ),
        cmd(
            "capture-toggle",
            if context.paused {
                "Resume capture"
            } else {
                "Pause capture"
            }
            .into(),
            "Capture",
            "record rules",
            CommandRun::Action(Box::new(actions::ToggleCapture)),
        ),
        cmd(
            "clear-all",
            "Clear all requests".into(),
            "Capture",
            "delete remove",
            CommandRun::Action(Box::new(actions::ClearCaptures)),
        ),
        cmd(
            "export-all",
            "Export all captures".into(),
            "Capture",
            "save archive zip har",
            CommandRun::Action(Box::new(actions::ExportAll)),
        ),
        cmd(
            "toggle-theme",
            format!(
                "Switch to {} theme",
                if context.dark { "light" } else { "dark" }
            ),
            "View",
            "appearance dark light",
            CommandRun::ToggleTheme,
        ),
        cmd(
            "toggle-inspector",
            "Toggle inspector".into(),
            "View",
            "panel show hide",
            CommandRun::Action(Box::new(actions::ToggleInspector)),
        ),
        cmd(
            "detach-inspector",
            "Detach inspector".into(),
            "View",
            "window popout open",
            CommandRun::Action(Box::new(actions::DetachInspector)),
        ),
        cmd(
            "inspector-right",
            "Inspector on right".into(),
            "View",
            "layout",
            CommandRun::Action(Box::new(actions::InspectorPositionRight)),
        ),
        cmd(
            "inspector-below",
            "Inspector below".into(),
            "View",
            "layout",
            CommandRun::Action(Box::new(actions::InspectorPositionBelow)),
        ),
        cmd(
            "sidebar-pin",
            if context.sidebar_pinned {
                "Unpin sidebar"
            } else {
                "Pin sidebar"
            }
            .into(),
            "View",
            "toggle sidebar expand",
            CommandRun::ToggleSidebarPin,
        ),
        cmd(
            "focus-search",
            "Focus search".into(),
            "General",
            "find filter",
            CommandRun::Action(Box::new(actions::FocusSearch)),
        ),
        cmd(
            "welcome-tour",
            "Show welcome tour".into(),
            "Help",
            "onboarding intro",
            CommandRun::Overlay(ActiveOverlay::Onboarding),
        ),
        cmd(
            "walkthrough",
            "Walkthrough".into(),
            "Help",
            "tour guide tooltips where help show",
            CommandRun::Overlay(ActiveOverlay::Walkthrough),
        ),
        cmd(
            "shortcut-sheet",
            "Keyboard shortcuts".into(),
            "Help",
            "keys help",
            CommandRun::Overlay(ActiveOverlay::ShortcutSheet),
        ),
    ]);
    for (id, name) in &context.saved_views {
        out.push(cmd(
            &format!("view:{id}"),
            format!("Apply saved filter: {name}"),
            "Saved filters",
            "filter view",
            CommandRun::ApplyView(id.clone()),
        ));
    }
    for (id, name) in &context.devices {
        out.push(cmd(
            &format!("device:{id}"),
            format!("Filter to device: {name}"),
            "Devices",
            "only show",
            CommandRun::FilterDevice(id.clone()),
        ));
    }
    out
}

// ---------------------------------------------------------------------------
// Matching (command-match.mjs)
// ---------------------------------------------------------------------------

/// Fuzzy match score and matched character indexes within the target title.
#[derive(Debug, Clone, PartialEq)]
pub struct FuzzyHit {
    pub score: f64,
    /// Matched character indexes in `text`.
    pub indexes: Vec<usize>,
}

fn is_boundary(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '_' | '/' | '·' | ':')
}

/// Subsequence fuzzy score; `None` when `query` does not match `text`.
#[must_use]
pub fn fuzzy_score(query: &str, text: &str) -> Option<FuzzyHit> {
    let q: Vec<char> = query.trim().to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    if q.is_empty() {
        return Some(FuzzyHit {
            score: 0.0,
            indexes: Vec::new(),
        });
    }
    if let Some(direct) = (0..=t.len().saturating_sub(q.len()))
        .find(|&i| t.len() >= q.len() && t[i..i + q.len()] == q[..])
    {
        let boundary = direct == 0 || is_boundary(t[direct - 1]);
        let score = 1000.0 + if boundary { 200.0 } else { 0.0 }
            - direct as f64
            - (t.len() - q.len()) as f64 * 0.1;
        return Some(FuzzyHit {
            score,
            indexes: (direct..direct + q.len()).collect(),
        });
    }
    let (mut score, mut from, mut last, mut indexes) = (0.0, 0usize, -2isize, Vec::new());
    let chars: Vec<char> = q.into_iter().filter(|c| *c != ' ').collect();
    for ch in chars {
        let at = (from..t.len()).find(|&i| t[i] == ch)?;
        let boundary = at == 0 || is_boundary(t[at - 1]);
        score += 10.0
            + if at as isize == last + 1 { 15.0 } else { 0.0 }
            + if boundary { 12.0 } else { 0.0 }
            - ((at - from).min(8) as f64) * 0.5;
        indexes.push(at);
        last = at as isize;
        from = at + 1;
    }
    Some(FuzzyHit { score, indexes })
}

/// Returns `(command index, highlighted title indexes)` ordered by match quality; with no query,
/// recent ids appear first followed by the original command order.
#[must_use]
pub fn filter_commands(
    commands: &[PaletteCommand],
    query: &str,
    recent: &[String],
) -> Vec<(usize, Vec<usize>)> {
    let rank = |id: &str| recent.iter().position(|r| r == id);
    if query.trim().is_empty() {
        let mut out: Vec<(usize, Vec<usize>)> =
            (0..commands.len()).map(|i| (i, Vec::new())).collect();
        out.sort_by_key(|(i, _)| (rank(&commands[*i].id).unwrap_or(usize::MAX), *i));
        return out;
    }
    let mut scored: Vec<(f64, usize, Vec<usize>)> = commands
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let best = fuzzy_score(query, &c.title).or_else(|| {
                fuzzy_score(query, &format!("{} {}", c.title, c.keywords)).map(|h| FuzzyHit {
                    score: h.score - 50.0,
                    indexes: Vec::new(),
                })
            })?;
            let bonus = rank(&c.id).map(|r| 5.0 - r as f64 * 0.1).unwrap_or(0.0);
            Some((best.score + bonus, i, best.indexes))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, i, idx)| (i, idx)).collect()
}

/// Prepends `id` to the recent command list without duplicates, capped at `limit`.
#[must_use]
pub fn push_recent(recent: &[String], id: &str, limit: usize) -> Vec<String> {
    std::iter::once(id.to_string())
        .chain(recent.iter().filter(|r| *r != id).cloned())
        .take(limit)
        .collect()
}

/// Executes a selected command after the palette has closed.
pub fn run_command(run: CommandRun, window: &mut Window, cx: &mut App) {
    let store = crate::store(cx);
    match run {
        CommandRun::Route(route) => crate::request_route(route, cx),
        CommandRun::Action(action) => window.dispatch_action(action, cx),
        CommandRun::Overlay(overlay) => super::show(overlay, cx),
        CommandRun::ToggleTheme => {
            let mode = store.read(cx).prefs.theme.toggled();
            crate::set_theme(mode, cx);
        }
        CommandRun::ToggleSidebarPin => store.update(cx, |s, cx| {
            s.toggle_sidebar_pinned();
            cx.notify();
        }),
        CommandRun::ApplyView(id) => store.update(cx, |s, cx| {
            if let Some(view) = s
                .snapshot
                .saved_filters
                .iter()
                .find(|v| v.id == id)
                .cloned()
            {
                daily_tools::apply_view(&mut s.filters, &view);
            }
            cx.notify();
        }),
        CommandRun::FilterDevice(id) => store.update(cx, |s, cx| {
            s.filters.device = Some(id);
            cx.notify();
        }),
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

static NEXT_PALETTE_ID: AtomicU64 = AtomicU64::new(1);

/// Interactive command palette view mounted inside [`super::OverlayHost`].
pub struct CommandPalette {
    id: u64,
    input: Entity<InputState>,
    commands: Vec<PaletteCommand>,
    active: usize,
    /// Tracks the result list so ↑/↓ keep the active row on screen.
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl CommandPalette {
    /// Returns keyboard focus to the search field after another prompt covered the palette.
    pub(super) fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |s, cx| s.focus(window, cx));
    }

    /// Creates and focuses the command palette input with commands for the current store state.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = ui::input(window, cx, "Command", "");
        input.update(cx, |s, cx| s.focus(window, cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if crate::store(cx).read(cx).overlay != ActiveOverlay::CommandPalette {
                    return;
                }
                match event {
                    InputEvent::Change => {
                        this.active = 0;
                        this.scroll.scroll_to_item(0);
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.confirm(window, cx),
                    _ => {}
                }
            },
        );
        Self {
            id: NEXT_PALETTE_ID.fetch_add(1, Ordering::Relaxed),
            input,
            commands: build_commands(&PaletteContext::from_store(cx)),
            active: 0,
            scroll: ScrollHandle::new(),
            _subscriptions: vec![sub],
        }
    }

    fn results(&self, cx: &App) -> Vec<(usize, Vec<usize>)> {
        let recent = crate::store(cx).read(cx).prefs.palette_recent.clone();
        filter_commands(&self.commands, &ui::value_of(&self.input, cx), &recent)
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let results = self.results(cx);
        let n = results.len();
        if n > 0 {
            self.active = (self.active as isize + delta).rem_euclid(n as isize) as usize;
            let query_empty = ui::value_of(&self.input, cx).trim().is_empty();
            let scroll_idx = if query_empty {
                let recent = crate::store(cx).read(cx).prefs.palette_recent.clone();
                item_child_index(&self.commands, &results, &recent, self.active)
            } else {
                self.active
            };
            self.scroll.scroll_to_item(scroll_idx);
        }
        cx.notify();
    }

    fn run_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(command) = self.commands.get(index).cloned() else {
            return;
        };
        let store = crate::store(cx);
        store.update(cx, |s, cx| {
            s.prefs.push_palette_recent(&command.id);
            s.save_prefs();
            cx.notify();
        });
        super::dismiss(cx);
        run_command(command.run, window, cx);
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((index, _)) = self.results(cx).get(self.active).cloned() {
            self.run_index(index, window, cx);
        }
    }
}

/// Drop `"Tools: "` from visible rows inside the Tools section; search still uses the full title.
fn display_title<'a>(title: &'a str, query_empty: bool) -> &'a str {
    if query_empty {
        title.strip_prefix("Tools: ").unwrap_or(title)
    } else {
        title
    }
}

/// Compute the child element index (accounting for section headers) of `active_row`.
fn item_child_index(
    commands: &[PaletteCommand],
    results: &[(usize, Vec<usize>)],
    recent: &[String],
    active_row: usize,
) -> usize {
    let mut last_section: Option<&'static str> = None;
    let mut child_idx = 0usize;
    for (row, (index, _)) in results.iter().enumerate() {
        let c = &commands[*index];
        let section = if recent.contains(&c.id) {
            "Recent"
        } else {
            c.group
        };
        if last_section != Some(section) {
            last_section = Some(section);
            child_idx += 1;
        }
        if row == active_row {
            return child_idx;
        }
        child_idx += 1;
    }
    child_idx
}

/// Title with the fuzzy-matched characters emphasised. On the selected row the accent colour has
/// no contrast against the selection fill, so matches are underlined in the selection text colour.
fn highlighted(title: &str, indexes: &[usize], accent: Hsla, selected: bool) -> AnyElement {
    if indexes.is_empty() {
        return div()
            .flex_1()
            .min_w(px(0.0))
            .truncate()
            .child(SharedString::from(title.to_string()))
            .into_any_element();
    }
    let mut row = div()
        .flex()
        .flex_1()
        .min_w(px(0.0))
        .overflow_hidden()
        .whitespace_nowrap();
    let mut run = String::new();
    let mut marked = false;
    let flush = |row: Div, run: &mut String, marked: bool| {
        if run.is_empty() {
            return row;
        }
        let text = SharedString::from(std::mem::take(run));
        row.child(if marked {
            div()
                .flex_none()
                .text_color(accent)
                .font_weight(FontWeight::SEMIBOLD)
                .when(selected, |d| d.underline())
                .child(text)
        } else {
            div().min_w(px(0.0)).truncate().child(text)
        })
    };
    for (i, ch) in title.chars().enumerate() {
        let hit = indexes.contains(&i);
        if hit != marked {
            row = flush(row, &mut run, marked);
            marked = hit;
        }
        run.push(ch);
    }
    flush(row, &mut run, marked).into_any_element()
}

impl Render for CommandPalette {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let (closing_gen, recent) = {
            let s = crate::store(cx).read(cx);
            let closing_gen = if s.overlay == ActiveOverlay::CommandPalette {
                None
            } else {
                s.closing_overlay
                    .as_ref()
                    .filter(|c| c.overlay == ActiveOverlay::CommandPalette)
                    .map(|c| c.generation)
            };
            (closing_gen, s.prefs.palette_recent.clone())
        };
        let closing = closing_gen.is_some();
        let results = self.results(cx);
        let query_empty = ui::value_of(&self.input, cx).trim().is_empty();
        self.active = self.active.min(results.len().saturating_sub(1));
        let viewport = window.viewport_size();
        // `command-palette.css`: the list is `min(380px, 56vh)` tall with 4px padding.
        let result_count = results.len();
        let query_text = ui::value_of(&self.input, cx).trim().to_string();
        let mut list = div()
            .id("palette-list")
            .max_h(px(380.0).min(viewport.height * 0.56))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .p(px(space::XS))
            .flex()
            .flex_col();
        if results.is_empty() {
            // Empty state: echo the query and hint how to recover.
            list = list.child(
                div()
                    .py(px(space::XXL))
                    .flex()
                    .flex_col()
                    .items_center()
                    .text_center()
                    .gap(px(space::XS))
                    .child(
                        div()
                            .text_size(px(typography::BASE))
                            .child(SharedString::from(format!(
                                "No commands match “{query_text}”"
                            ))),
                    )
                    .child(ui::muted(
                        "Try a tool, setting or device name, e.g. “replay” or “theme”.",
                        &p,
                    )),
            );
        }
        let mut last_section: Option<&'static str> = None;
        for (row, (index, marks)) in results.into_iter().enumerate() {
            let c = &self.commands[index];
            let selected = row == self.active;
            let section = if query_empty && recent.contains(&c.id) {
                "Recent"
            } else {
                c.group
            };
            if query_empty && last_section != Some(section) {
                let first = last_section.is_none();
                last_section = Some(section);
                list = list.child(
                    div()
                        .flex_none()
                        .px(px(space::LG))
                        .pt(px(if first { space::XS } else { space::MD }))
                        .pb(px(space::XXS))
                        .child(ui::h3(section, &p).mt(px(0.0)).mb(px(0.0))),
                );
            }
            let shown_title = display_title(&c.title, query_empty);
            let shown_marks = if query_empty {
                &[][..]
            } else {
                marks.as_slice()
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("palette-{}", c.id)))
                    .h(px(metrics::PALETTE_ITEM_HEIGHT))
                    .flex_none()
                    .px(px(space::LG))
                    .flex()
                    .items_center()
                    .gap(px(space::LG))
                    .rounded(px(radii::SELECTED_ROW))
                    .when(selected, |d| {
                        d.bg(p.selection.to_hsla())
                            .text_color(p.selection_text.to_hsla())
                    })
                    .when(!closing, |d| {
                        d.cursor_pointer()
                            .tooltip_text(c.title.clone())
                            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                                if this.active != row {
                                    this.active = row;
                                    cx.notify();
                                }
                            }))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.run_index(index, window, cx)
                            }))
                    })
                    .child(highlighted(
                        shown_title,
                        shown_marks,
                        if selected {
                            p.selection_text.to_hsla()
                        } else {
                            p.accent.to_hsla()
                        },
                        selected,
                    ))
                    // Group label: shown only while searching so the browsed list stays uncluttered.
                    .when(!query_empty, |d| {
                        d.child(
                            div()
                                .w(px(80.0))
                                .flex_none()
                                .text_right()
                                .truncate()
                                .text_size(px(11.0))
                                .text_color(if selected {
                                    p.selection_muted.to_hsla()
                                } else {
                                    p.muted.to_hsla()
                                })
                                .child(section),
                        )
                    })
                    .child(
                        div()
                            .min_w(px(40.0))
                            .flex_none()
                            .flex()
                            .justify_end()
                            .children(c.shortcut.map(|k| {
                                ui::kbd(k, &p)
                                    .when(selected, |d| d.text_color(p.selection_muted.to_hsla()))
                            })),
                    ),
            );
        }
        let top = viewport.height * metrics::PALETTE_TOP_VH;
        let max_width = viewport.width - px(metrics::OVERLAY_VIEWPORT_GUTTER);
        let width = px(metrics::PALETTE_WIDTH).min(max_width);
        let glass_active = glass::is_active(cx);
        let card = div()
            .w_full()
            .flex()
            .flex_col()
            .rounded(px(radii::DIALOG))
            .overflow_hidden()
            .when(!closing, |d| d.occlude())
            .child(
                div()
                    .h(px(metrics::PALETTE_INPUT_HEIGHT))
                    // Input adds its own inner horizontal padding; 6px aligns text with rows (16px).
                    .px(px(6.0))
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(p.line.to_hsla())
                    .text_size(px(typography::PALETTE_INPUT))
                    .child(Input::new(&self.input).appearance(false)),
            )
            .child(list)
            .child(
                // Footer hint bar: result count on the left, grouped key hints on the right.
                div()
                    .h(px(metrics::FOOTER_HEIGHT))
                    .flex_none()
                    .px(px(space::LG))
                    .flex()
                    .items_center()
                    .gap(px(space::LG))
                    .border_t_1()
                    .border_color(p.line.to_hsla())
                    .text_size(px(11.0))
                    .text_color(p.muted.to_hsla())
                    .child(div().flex_1().child(SharedString::from(match result_count {
                        0 => "No results".to_string(),
                        1 => "1 result".to_string(),
                        n if query_empty => format!("{n} commands"),
                        n => format!("{n} results"),
                    })))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .child(ui::kbd("↑↓", &p))
                            .child("navigate"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .child(ui::kbd("↵", &p))
                            .child("run"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .child(ui::kbd("esc", &p))
                            .child("close"),
                    ),
            );
        let surface = div()
            .w_full()
            .when(!glass_active, |d| d.shadow_lg().rounded(px(radii::DIALOG)))
            .child(glass_scope_begin("ov-palette"))
            .child(glass_capsule(
                "ov-command-palette",
                GlassSpec {
                    style: GlassStyle::Regular,
                    radius: GlassRadius::Fixed(radii::DIALOG),
                    tint: Some(p.panel.opacity(0.55)),
                    layer: GlassLayer::Overlay,
                    scope: "ov-palette",
                    fallback_bg: p.panel,
                    fallback_border: Some(p.line_strong),
                },
                card,
            ))
            .child(glass_scope_sweep("ov-palette"));
        if let Some(exit_gen) = closing_gen {
            return div()
                .absolute()
                .top(top)
                .left((viewport.width - width) / 2.0)
                .w(width)
                .child(surface)
                .with_animation(
                    SharedString::from(format!("palette-out-{}-{}", self.id, exit_gen)),
                    Animation::new(Duration::from_millis(motion::EXIT_MS))
                        .with_easing(ease_out_quint()),
                    move |el, d| {
                        el.opacity(1.0 - d)
                            .top(top - px(motion::DIALOG_SLIDE_PX * d))
                    },
                )
                .into_any_element();
        }
        let anim_id = SharedString::from(format!("palette-in-{}", self.id));
        div()
            .key_context(contexts::COMMAND_PALETTE)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "down" => this.step(1, cx),
                    "up" => this.step(-1, cx),
                    "escape" => super::dismiss(cx),
                    "enter" => this.confirm(window, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &actions::PaletteNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &actions::PalettePrev, _, cx| this.step(-1, cx)))
            .on_action(
                cx.listener(|this, _: &actions::PaletteConfirm, window, cx| {
                    this.confirm(window, cx)
                }),
            )
            .on_action(cx.listener(|_, _: &actions::PaletteDismiss, _, cx| super::dismiss(cx)))
            .absolute()
            .top(top)
            .left((viewport.width - width) / 2.0)
            .w(width)
            .child(surface)
            .with_animation(
                anim_id,
                Animation::new(Duration::from_millis(motion::DIALOG_IN_MS))
                    .with_easing(ease_out_quint()),
                move |el, d| {
                    el.opacity(d)
                        .top(top - px(motion::DIALOG_SLIDE_PX * (1.0 - d)))
                },
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands() -> Vec<PaletteCommand> {
        build_commands(&PaletteContext {
            dark: true,
            saved_views: vec![("v1".into(), "Errors".into())],
            devices: vec![("ios-simulator:U".into(), "iPhone 16".into())],
            ..Default::default()
        })
    }

    #[test]
    fn fuzzy_prefers_direct_boundary_matches() {
        let direct = fuzzy_score("rep", "Tools: Replay").unwrap();
        assert_eq!(direct.indexes, vec![7, 8, 9]);
        assert!(direct.score > 1000.0);
        let mid = fuzzy_score("lay", "Tools: Replay").unwrap();
        assert!(direct.score > mid.score, "boundary bonus");
        let sub = fuzzy_score("tmc", "Tools: Map Local").unwrap();
        assert!(sub.score < 1000.0 && sub.indexes.len() == 3);
        assert!(fuzzy_score("zzz", "Tools: Replay").is_none());
        assert_eq!(fuzzy_score("  ", "x").unwrap().score, 0.0);
    }

    #[test]
    fn titles_beat_keywords_and_agent_settings_is_listed() {
        let cmds = commands();
        let results = filter_commands(&cmds, "agent", &[]);
        assert_eq!(cmds[results[0].0].title, "Settings: Agent (MCP)");
        assert!(matches!(
            &cmds[results[0].0].run,
            CommandRun::Route(UtilityWindowRoute::Settings {
                section: Some(SettingsSection::Agent)
            })
        ));
        let token = filter_commands(&cmds, "token", &[]);
        assert_eq!(cmds[token[0].0].id, "agent-settings", "keyword match");
        assert!(token[0].1.is_empty(), "keyword matches highlight nothing");
        assert!(cmds.iter().any(|c| c.title == "Apply saved filter: Errors"));
        assert!(
            cmds.iter()
                .any(|c| c.title == "Filter to device: iPhone 16")
        );
        assert!(cmds.iter().any(|c| c.title == "Switch to light theme"));
        assert!(
            !cmds
                .iter()
                .any(|c| c.group == "Tools" && c.title.contains("MCP")),
            "MCP is not a tool"
        );
    }

    #[test]
    fn recents_order_and_cap() {
        let cmds = commands();
        let recent = vec!["lab-codecs".to_string(), "settings".to_string()];
        let empty = filter_commands(&cmds, "", &recent);
        assert_eq!(cmds[empty[0].0].id, "lab-codecs");
        assert_eq!(cmds[empty[1].0].id, "settings");
        assert_eq!(cmds[empty[2].0].id, "map-local", "then original order");
        let mut list: Vec<String> = Vec::new();
        for i in 0..10 {
            list = push_recent(&list, &format!("cmd-{i}"), RECENT_LIMIT);
        }
        assert_eq!(list.len(), 6);
        assert_eq!(list[0], "cmd-9");
        let list = push_recent(&list, "cmd-5", RECENT_LIMIT);
        assert_eq!(list[..2], ["cmd-5".to_string(), "cmd-9".to_string()]);
        assert_eq!(list.len(), 6);
    }
}
