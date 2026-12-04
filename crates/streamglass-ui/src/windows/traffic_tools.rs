//! Tools ▸ Traffic: Map Local, Map Remote, Rewrite, Block and Network Conditioner
//! (`TrafficTools.tsx`, `TrafficRules.tsx`, spec §3.E).
//!
//! The panel edits a local draft of [`TrafficRulesConfig`] loaded with
//! `UiBackendBridge::get_traffic_tools` and saves it with `save_traffic_tools(config,
//! expected_revision)`; the engine validates and rejects stale revisions ("changed elsewhere").
//! Rule rows: enable checkbox, name, pattern, summary chip, move up/down and delete, with one
//! open editor at a time. Groups (Map Remote / Rewrite / Block) can be enabled or disabled as a
//! whole. Map Local reads its response body through the native `cx.prompt_for_paths` picker.

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use streamglass_core::{
    BlockRule, HeaderOp, MapLocalRule, MapRemoteRule, NetworkConditioner, RewriteRule,
    TrafficRulesConfig,
};

use super::tools_window::tool_empty;
use super::ui;
use crate::bridge::ToolId;
use crate::components::TooltipText as _;
use crate::components::editor_support;
use crate::theme::metrics;

/// Network Conditioner presets (`TrafficTools.tsx` `PRESETS`).
pub const PRESETS: [(&str, &str, u32, u64, u64); 7] = [
    ("offline", "Offline", 30000, 1, 1),
    ("2g", "2G", 300, 50, 20),
    ("slow-3g", "Slow 3G", 400, 400, 100),
    ("fast-3g", "Fast 3G", 150, 1600, 750),
    ("4g", "4G/LTE", 50, 12000, 5000),
    ("wifi", "Wi-Fi", 10, 30000, 15000),
    ("none", "No limit", 0, 0, 0),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleList {
    MapLocal,
    MapRemote,
    Rewrite,
    Block,
}

impl RuleList {
    pub fn for_tool(tool: ToolId) -> Option<Self> {
        match tool {
            ToolId::MapLocal => Some(Self::MapLocal),
            ToolId::MapRemote => Some(Self::MapRemote),
            ToolId::Rewrite => Some(Self::Rewrite),
            ToolId::Block => Some(Self::Block),
            _ => None,
        }
    }
    fn empty_label(self) -> &'static str {
        match self {
            Self::MapLocal => "No rules",
            Self::MapRemote => "No Map Remote rules",
            Self::Rewrite => "No Rewrite rules",
            Self::Block => "No Block rules",
        }
    }
    fn intro(self) -> &'static str {
        match self {
            Self::MapLocal => {
                "Answer matching requests from a file on this Mac instead of the server."
            }
            Self::MapRemote => {
                "Send matching requests to another server, keeping the app unchanged."
            }
            Self::Rewrite => "Set or remove headers, change the status, or replace text in bodies.",
            Self::Block => {
                "Answer matching requests with a fixed response, or close the connection."
            }
        }
    }
}

/// One row of a rule list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub method: String,
    pub pattern: String,
    pub group: Option<String>,
    pub summary: String,
}

pub fn rule_rows(config: &TrafficRulesConfig, list: RuleList) -> Vec<RuleRow> {
    match list {
        RuleList::MapLocal => config
            .map_local_rules
            .iter()
            .map(|r| RuleRow {
                id: r.id.clone(),
                name: r.name.clone(),
                enabled: r.enabled,
                method: r.method.clone(),
                pattern: r.pattern.clone(),
                group: None,
                summary: format!(
                    "{} · {}",
                    r.status_code,
                    r.file_name.clone().unwrap_or_else(|| "inline body".into())
                ),
            })
            .collect(),
        RuleList::MapRemote => config
            .map_remote_rules
            .iter()
            .map(|r| RuleRow {
                id: r.id.clone(),
                name: r.name.clone(),
                enabled: r.enabled,
                method: r.method.clone(),
                pattern: r.pattern.clone(),
                group: r.group.clone(),
                summary: format!(
                    "→ {}://{}{}",
                    r.scheme,
                    r.host,
                    r.port.map(|p| format!(":{p}")).unwrap_or_default()
                ),
            })
            .collect(),
        RuleList::Rewrite => config
            .rewrite_rules
            .iter()
            .map(|r| RuleRow {
                id: r.id.clone(),
                name: r.name.clone(),
                enabled: r.enabled,
                method: r.method.clone(),
                pattern: r.pattern.clone(),
                group: r.group.clone(),
                summary: rewrite_summary(r),
            })
            .collect(),
        RuleList::Block => config
            .block_rules
            .iter()
            .map(|r| RuleRow {
                id: r.id.clone(),
                name: r.name.clone(),
                enabled: r.enabled,
                method: r.method.clone(),
                pattern: r.pattern.clone(),
                group: r.group.clone(),
                summary: if r.action == "close" {
                    "Close connection".into()
                } else {
                    format!("Respond {}", r.status_code)
                },
            })
            .collect(),
    }
}

fn rewrite_summary(rule: &RewriteRule) -> String {
    let mut parts = vec![if rule.phase == "request" {
        "Request".to_string()
    } else {
        "Response".to_string()
    }];
    if let Some(op) = rule.header_ops.as_ref().and_then(|o| o.first()) {
        parts.push(format!(
            "{} {}",
            if op.op == "remove" { "Remove" } else { "Set" },
            op.name
        ));
    }
    if let Some(status) = rule.status_code {
        parts.push(format!("status {status}"));
    }
    if rule.body_find.as_deref().is_some_and(|f| !f.is_empty()) {
        parts.push("body replace".into());
    }
    parts.join(" · ")
}

fn swap_in<T>(list: &mut [T], index: usize, delta: isize) -> bool {
    let Some(target) = index.checked_add_signed(delta).filter(|t| *t < list.len()) else {
        return false;
    };
    if index >= list.len() {
        return false;
    }
    list.swap(index, target);
    true
}

/// Move a rule up (`delta = -1`) or down (`+1`); order is match priority.
pub fn move_rule(
    config: &mut TrafficRulesConfig,
    list: RuleList,
    index: usize,
    delta: isize,
) -> bool {
    match list {
        RuleList::MapLocal => swap_in(&mut config.map_local_rules, index, delta),
        RuleList::MapRemote => swap_in(&mut config.map_remote_rules, index, delta),
        RuleList::Rewrite => swap_in(&mut config.rewrite_rules, index, delta),
        RuleList::Block => swap_in(&mut config.block_rules, index, delta),
    }
}

pub fn remove_rule(config: &mut TrafficRulesConfig, list: RuleList, id: &str) {
    match list {
        RuleList::MapLocal => config.map_local_rules.retain(|r| r.id != id),
        RuleList::MapRemote => config.map_remote_rules.retain(|r| r.id != id),
        RuleList::Rewrite => config.rewrite_rules.retain(|r| r.id != id),
        RuleList::Block => config.block_rules.retain(|r| r.id != id),
    }
}

pub fn set_rule_enabled(config: &mut TrafficRulesConfig, list: RuleList, id: &str, enabled: bool) {
    match list {
        RuleList::MapLocal => config
            .map_local_rules
            .iter_mut()
            .filter(|r| r.id == id)
            .for_each(|r| r.enabled = enabled),
        RuleList::MapRemote => config
            .map_remote_rules
            .iter_mut()
            .filter(|r| r.id == id)
            .for_each(|r| r.enabled = enabled),
        RuleList::Rewrite => config
            .rewrite_rules
            .iter_mut()
            .filter(|r| r.id == id)
            .for_each(|r| r.enabled = enabled),
        RuleList::Block => config
            .block_rules
            .iter_mut()
            .filter(|r| r.id == id)
            .for_each(|r| r.enabled = enabled),
    }
}

/// Enable or disable every rule of a group (`set_traffic_rule_group_enabled`).
pub fn set_group_enabled(
    config: &mut TrafficRulesConfig,
    list: RuleList,
    group: &str,
    enabled: bool,
) -> usize {
    let matches = |g: &Option<String>| g.as_deref() == Some(group);
    let mut n = 0;
    match list {
        RuleList::MapLocal => {}
        RuleList::MapRemote => config
            .map_remote_rules
            .iter_mut()
            .filter(|r| matches(&r.group))
            .for_each(|r| {
                r.enabled = enabled;
                n += 1;
            }),
        RuleList::Rewrite => config
            .rewrite_rules
            .iter_mut()
            .filter(|r| matches(&r.group))
            .for_each(|r| {
                r.enabled = enabled;
                n += 1;
            }),
        RuleList::Block => config
            .block_rules
            .iter_mut()
            .filter(|r| matches(&r.group))
            .for_each(|r| {
                r.enabled = enabled;
                n += 1;
            }),
    }
    n
}

/// Distinct non-empty groups in rule order.
pub fn groups(rows: &[RuleRow]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for g in rows
        .iter()
        .filter_map(|r| r.group.clone())
        .filter(|g| !g.is_empty())
    {
        if !out.contains(&g) {
            out.push(g);
        }
    }
    out
}

/// Append a fresh rule and return its id.
pub fn add_rule(config: &mut TrafficRulesConfig, list: RuleList) -> String {
    let id = ui::fresh_id(match list {
        RuleList::MapLocal => "local",
        RuleList::MapRemote => "remote",
        RuleList::Rewrite => "rewrite",
        RuleList::Block => "block",
    });
    match list {
        RuleList::MapLocal => config.map_local_rules.push(MapLocalRule {
            id: id.clone(),
            name: "Local response".into(),
            enabled: true,
            method: "*".into(),
            pattern: "*".into(),
            status_code: 200,
            headers: Vec::new(),
            body_base64: String::new(),
            file_name: None,
            event_delays_ms: None,
        }),
        RuleList::MapRemote => config.map_remote_rules.push(MapRemoteRule {
            id: id.clone(),
            name: "Map Remote".into(),
            enabled: false,
            method: "*".into(),
            pattern: "*".into(),
            group: None,
            scheme: "https".into(),
            host: "staging.example.com".into(),
            port: None,
            path_from: None,
            path_to: None,
            keep_host: None,
            header_ops: None,
        }),
        RuleList::Rewrite => config.rewrite_rules.push(RewriteRule {
            id: id.clone(),
            name: "Rewrite".into(),
            enabled: false,
            method: "*".into(),
            pattern: "*".into(),
            group: None,
            phase: "response".into(),
            header_ops: Some(vec![HeaderOp {
                op: "set".into(),
                name: "x-streamglass".into(),
                value: Some("1".into()),
            }]),
            status_code: None,
            body_find: None,
            body_replace: None,
        }),
        RuleList::Block => config.block_rules.push(BlockRule {
            id: id.clone(),
            name: "Block".into(),
            enabled: false,
            method: "*".into(),
            pattern: "*".into(),
            group: None,
            action: "respond".into(),
            status_code: 403,
            body: None,
        }),
    }
    id
}

/// Apply a preset (custom values stay editable afterwards).
pub fn apply_preset(network: &mut NetworkConditioner, preset: &str) -> bool {
    let Some((_, _, delay, down, up)) = PRESETS.iter().find(|p| p.0 == preset) else {
        return false;
    };
    network.delay_ms = *delay;
    network.download_kbps = *down;
    network.upload_kbps = *up;
    network.enabled = preset != "none";
    true
}

/// Which preset the current values match (`None` → the dashed "Custom" chip).
pub fn matching_preset(network: &NetworkConditioner) -> Option<&'static str> {
    PRESETS
        .iter()
        .find(|(_, _, d, down, up)| {
            network.delay_ms == *d && network.download_kbps == *down && network.upload_kbps == *up
        })
        .map(|p| p.0)
}

fn opt(text: String) -> Option<String> {
    let t = text.trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// Guess a Content-Type for a picked response file.
pub fn content_type_for(file_name: &str) -> &'static str {
    let lower = file_name.to_lowercase();
    match lower.rsplit('.').next().unwrap_or("") {
        "json" => "application/json",
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript",
        "css" => "text/css",
        "xml" => "application/xml",
        "txt" | "log" => "text/plain; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "sse" | "event-stream" => "text/event-stream",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

struct EditorInputs {
    name: Entity<InputState>,
    method: Entity<InputState>,
    pattern: Entity<InputState>,
    status: Entity<InputState>,
    group: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    path_from: Entity<InputState>,
    path_to: Entity<InputState>,
    header_name: Entity<InputState>,
    header_value: Entity<InputState>,
    find: Entity<InputState>,
    replace: Entity<InputState>,
    headers: Entity<EditorState>,
    body: Entity<EditorState>,
    delay: Entity<InputState>,
    download: Entity<InputState>,
    upload: Entity<InputState>,
    host_pattern: Entity<InputState>,
    device: Entity<InputState>,
    query: Entity<InputState>,
}

pub struct TrafficToolsPanel {
    tool: ToolId,
    config: Option<TrafficRulesConfig>,
    baseline: Option<TrafficRulesConfig>,
    revision: u64,
    open: Option<(RuleList, String)>,
    inputs: EditorInputs,
    loading_editor: bool,
    network_inputs_loaded: bool,
    busy: bool,
    error: String,
    notice: String,
    parent_scroll: Option<ScrollHandle>,
    _subscriptions: Vec<Subscription>,
}

impl TrafficToolsPanel {
    pub fn new(tool: ToolId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let code_editor =
            |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
                cx.new(|cx| {
                    EditorState::new(window, cx)
                        .line_number(true)
                        .searchable(true)
                        .replaceable(true)
                        .soft_wrap(true)
                        .scroll_bounce(false)
                        .scroll_beyond_last_line(Some(0))
                        .context_menu(true)
                        .placeholder(placeholder)
                })
            };
        let inputs = EditorInputs {
            name: ui::input(window, cx, "Name", ""),
            method: ui::input(window, cx, "*", ""),
            pattern: ui::input(window, cx, "*api.example.com/v1/*", ""),
            status: ui::input(window, cx, "200", ""),
            group: ui::input(window, cx, "Group (optional)", ""),
            host: ui::input(window, cx, "staging.example.com", ""),
            port: ui::input(window, cx, "Port (optional)", ""),
            path_from: ui::input(window, cx, "/v1/", ""),
            path_to: ui::input(window, cx, "/v2/", ""),
            header_name: ui::input(window, cx, "Header name", ""),
            header_value: ui::input(window, cx, "Value", ""),
            find: ui::input(window, cx, "Find in body", ""),
            replace: ui::input(window, cx, "With", ""),
            headers: code_editor("Content-Type: application/json", window, cx),
            body: code_editor("Response text", window, cx),
            delay: ui::input(window, cx, "0", ""),
            download: ui::input(window, cx, "0", ""),
            upload: ui::input(window, cx, "0", ""),
            host_pattern: ui::input(window, cx, "*", ""),
            device: ui::input(window, cx, "All devices", ""),
            query: ui::input(window, cx, "Search rules", ""),
        };
        let mut subs = Vec::new();
        for state in [
            &inputs.name,
            &inputs.method,
            &inputs.pattern,
            &inputs.status,
            &inputs.group,
            &inputs.host,
            &inputs.port,
            &inputs.path_from,
            &inputs.path_to,
            &inputs.header_name,
            &inputs.header_value,
            &inputs.find,
            &inputs.replace,
        ] {
            subs.push(
                cx.subscribe(state, |this: &mut Self, _, e: &InputEvent, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.write_back(cx);
                    }
                }),
            );
        }
        for state in [&inputs.headers, &inputs.body] {
            subs.push(
                cx.subscribe(state, |this: &mut Self, _, e: &InputEvent, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.write_back(cx);
                    }
                }),
            );
            subs.push(editor_support::observe_editor_search(state, window, cx));
        }
        for state in [
            &inputs.delay,
            &inputs.download,
            &inputs.upload,
            &inputs.host_pattern,
            &inputs.device,
        ] {
            subs.push(
                cx.subscribe(state, |this: &mut Self, _, e: &InputEvent, cx| {
                    if matches!(e, InputEvent::Change) {
                        this.write_back_network(cx);
                    }
                }),
            );
        }
        subs.push(
            cx.subscribe(&inputs.query, |_: &mut Self, _, _: &InputEvent, cx| {
                cx.notify()
            }),
        );
        let mut this = Self {
            tool,
            config: None,
            baseline: None,
            revision: 0,
            open: None,
            inputs,
            loading_editor: false,
            network_inputs_loaded: false,
            busy: false,
            error: String::new(),
            notice: String::new(),
            parent_scroll: None,
            _subscriptions: subs,
        };
        this.reload(cx);
        this
    }

    pub fn set_parent_scroll(&mut self, scroll: ScrollHandle) {
        self.parent_scroll = Some(scroll);
    }

    pub fn set_tool(&mut self, tool: ToolId, cx: &mut Context<Self>) {
        self.tool = tool;
        self.error.clear();
        self.notice.clear();
        cx.notify();
    }

    pub fn is_dirty(&self) -> bool {
        self.config.is_some() && self.config != self.baseline
    }

    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        let revision = crate::store(cx).read(cx).snapshot.traffic_tools_revision;
        ui::spawn_bridge(
            cx,
            |b| b.get_traffic_tools(),
            move |this: &mut Self, result, _| match result {
                Ok(config) => {
                    this.baseline = Some(config.clone());
                    this.config = Some(config);
                    this.network_inputs_loaded = false;
                    this.revision = revision;
                }
                Err(e) => this.error = e,
            },
        );
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.config.clone() else {
            return;
        };
        let revision = self.revision;
        self.busy = true;
        self.error.clear();
        self.notice.clear();
        cx.notify();
        let saved = config.clone();
        ui::spawn_bridge(
            cx,
            move |b| b.save_traffic_tools(config, revision),
            move |this: &mut Self, result, _| {
                this.busy = false;
                match result {
                    Ok(next) => {
                        this.revision = next;
                        this.baseline = Some(saved);
                        this.notice = "Saved.".into();
                    }
                    Err(e) => this.error = e,
                }
            },
        );
    }

    fn open_rule(
        &mut self,
        list: RuleList,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open = id.clone().map(|id| (list, id.clone()));
        let Some(id) = id else {
            cx.notify();
            return;
        };
        let Some(config) = self.config.clone() else {
            return;
        };
        self.loading_editor = true;
        let i = &self.inputs;
        let set = |s: &Entity<InputState>,
                   v: String,
                   window: &mut Window,
                   cx: &mut Context<Self>| ui::set_input(s, v, window, cx);
        let set_area =
            |s: &Entity<EditorState>, v: String, window: &mut Window, cx: &mut Context<Self>| {
                s.update(cx, |s, cx| s.set_value(v, window, cx));
            };
        let (name, method, pattern, status) = match list {
            RuleList::MapLocal => config.map_local_rules.iter().find(|r| r.id == id).map(|r| {
                (
                    r.name.clone(),
                    r.method.clone(),
                    r.pattern.clone(),
                    r.status_code.to_string(),
                )
            }),
            RuleList::MapRemote => config
                .map_remote_rules
                .iter()
                .find(|r| r.id == id)
                .map(|r| {
                    (
                        r.name.clone(),
                        r.method.clone(),
                        r.pattern.clone(),
                        String::new(),
                    )
                }),
            RuleList::Rewrite => config.rewrite_rules.iter().find(|r| r.id == id).map(|r| {
                (
                    r.name.clone(),
                    r.method.clone(),
                    r.pattern.clone(),
                    r.status_code.map(|s| s.to_string()).unwrap_or_default(),
                )
            }),
            RuleList::Block => config.block_rules.iter().find(|r| r.id == id).map(|r| {
                (
                    r.name.clone(),
                    r.method.clone(),
                    r.pattern.clone(),
                    r.status_code.to_string(),
                )
            }),
        }
        .unwrap_or_default();
        let (name_s, method_s, pattern_s, status_s) = (
            i.name.clone(),
            i.method.clone(),
            i.pattern.clone(),
            i.status.clone(),
        );
        set(&name_s, name, window, cx);
        set(&method_s, method, window, cx);
        set(&pattern_s, pattern, window, cx);
        set(&status_s, status, window, cx);
        let i = &self.inputs;
        let (group, host, port, from, to, hname, hvalue, find, replace, body, headers) = (
            i.group.clone(),
            i.host.clone(),
            i.port.clone(),
            i.path_from.clone(),
            i.path_to.clone(),
            i.header_name.clone(),
            i.header_value.clone(),
            i.find.clone(),
            i.replace.clone(),
            i.body.clone(),
            i.headers.clone(),
        );
        match list {
            RuleList::MapLocal => {
                if let Some(r) = config.map_local_rules.iter().find(|r| r.id == id) {
                    set_area(&headers, ui::header_lines(&r.headers), window, cx);
                }
            }
            RuleList::MapRemote => {
                if let Some(r) = config.map_remote_rules.iter().find(|r| r.id == id) {
                    set(&group, r.group.clone().unwrap_or_default(), window, cx);
                    set(&host, r.host.clone(), window, cx);
                    set(
                        &port,
                        r.port.map(|p| p.to_string()).unwrap_or_default(),
                        window,
                        cx,
                    );
                    set(&from, r.path_from.clone().unwrap_or_default(), window, cx);
                    set(&to, r.path_to.clone().unwrap_or_default(), window, cx);
                }
            }
            RuleList::Rewrite => {
                if let Some(r) = config.rewrite_rules.iter().find(|r| r.id == id) {
                    let op = r.header_ops.as_ref().and_then(|o| o.first()).cloned();
                    set(&group, r.group.clone().unwrap_or_default(), window, cx);
                    set(
                        &hname,
                        op.as_ref().map(|o| o.name.clone()).unwrap_or_default(),
                        window,
                        cx,
                    );
                    set(
                        &hvalue,
                        op.and_then(|o| o.value).unwrap_or_default(),
                        window,
                        cx,
                    );
                    set(&find, r.body_find.clone().unwrap_or_default(), window, cx);
                    set(
                        &replace,
                        r.body_replace.clone().unwrap_or_default(),
                        window,
                        cx,
                    );
                }
            }
            RuleList::Block => {
                if let Some(r) = config.block_rules.iter().find(|r| r.id == id) {
                    set(&group, r.group.clone().unwrap_or_default(), window, cx);
                    set_area(&body, r.body.clone().unwrap_or_default(), window, cx);
                }
            }
        }
        self.loading_editor = false;
        cx.notify();
    }

    /// Copy the open editor's inputs into the draft rule.
    fn write_back(&mut self, cx: &mut Context<Self>) {
        if self.loading_editor {
            return;
        }
        let Some((list, id)) = self.open.clone() else {
            return;
        };
        let v = |s: &Entity<InputState>| ui::value_of(s, cx);
        let i = &self.inputs;
        let (name, method, pattern, status, group) = (
            v(&i.name),
            v(&i.method),
            v(&i.pattern),
            v(&i.status),
            v(&i.group),
        );
        let (host, port, from, to, hname, hvalue, find, replace) = (
            v(&i.host),
            v(&i.port),
            v(&i.path_from),
            v(&i.path_to),
            v(&i.header_name),
            v(&i.header_value),
            v(&i.find),
            v(&i.replace),
        );
        let headers = i.headers.read(cx).value().to_string();
        let body = i.body.read(cx).value().to_string();
        let Some(config) = self.config.as_mut() else {
            return;
        };
        let method = if method.trim().is_empty() {
            "*".to_string()
        } else {
            method.trim().to_uppercase()
        };
        match list {
            RuleList::MapLocal => {
                if let Some(r) = config.map_local_rules.iter_mut().find(|r| r.id == id) {
                    r.name = name;
                    r.method = method;
                    r.pattern = pattern;
                    if let Ok(s) = status.trim().parse() {
                        r.status_code = s;
                    }
                    r.headers = ui::parse_header_lines(&headers);
                }
            }
            RuleList::MapRemote => {
                if let Some(r) = config.map_remote_rules.iter_mut().find(|r| r.id == id) {
                    r.name = name;
                    r.method = method;
                    r.pattern = pattern;
                    r.group = opt(group);
                    r.host = host.trim().to_string();
                    r.port = port.trim().parse().ok();
                    r.path_from = opt(from);
                    r.path_to = opt(to);
                }
            }
            RuleList::Rewrite => {
                if let Some(r) = config.rewrite_rules.iter_mut().find(|r| r.id == id) {
                    r.name = name;
                    r.method = method;
                    r.pattern = pattern;
                    r.group = opt(group);
                    r.status_code = status.trim().parse().ok();
                    let op_kind = r
                        .header_ops
                        .as_ref()
                        .and_then(|o| o.first())
                        .map(|o| o.op.clone())
                        .unwrap_or_else(|| "set".into());
                    r.header_ops = opt(hname).map(|n| {
                        vec![HeaderOp {
                            value: (op_kind != "remove").then(|| hvalue.clone()),
                            op: op_kind.clone(),
                            name: n,
                        }]
                    });
                    r.body_find = opt(find);
                    r.body_replace = r.body_find.as_ref().map(|_| replace);
                }
            }
            RuleList::Block => {
                if let Some(r) = config.block_rules.iter_mut().find(|r| r.id == id) {
                    r.name = name;
                    r.method = method;
                    r.pattern = pattern;
                    r.group = opt(group);
                    if let Ok(s) = status.trim().parse() {
                        r.status_code = s;
                    }
                    r.body = (!body.is_empty()).then_some(body);
                }
            }
        }
        cx.notify();
    }

    fn load_network_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(n) = self.config.as_ref().map(|c| c.network.clone()) else {
            return;
        };
        self.network_inputs_loaded = true;
        self.loading_editor = true;
        let i = &self.inputs;
        let (d, down, up, hp, dev) = (
            i.delay.clone(),
            i.download.clone(),
            i.upload.clone(),
            i.host_pattern.clone(),
            i.device.clone(),
        );
        ui::set_input(&d, n.delay_ms.to_string(), window, cx);
        ui::set_input(&down, n.download_kbps.to_string(), window, cx);
        ui::set_input(&up, n.upload_kbps.to_string(), window, cx);
        ui::set_input(&hp, n.host_pattern.clone(), window, cx);
        ui::set_input(&dev, n.device_id.clone(), window, cx);
        self.loading_editor = false;
    }

    fn write_back_network(&mut self, cx: &mut Context<Self>) {
        if self.loading_editor {
            return;
        }
        let v = |s: &Entity<InputState>| ui::value_of(s, cx);
        let i = &self.inputs;
        let (d, down, up, hp, dev) = (
            v(&i.delay),
            v(&i.download),
            v(&i.upload),
            v(&i.host_pattern),
            v(&i.device),
        );
        let Some(n) = self.config.as_mut().map(|c| &mut c.network) else {
            return;
        };
        if let Ok(x) = d.trim().parse() {
            n.delay_ms = x;
        }
        if let Ok(x) = down.trim().parse() {
            n.download_kbps = x;
        }
        if let Ok(x) = up.trim().parse() {
            n.upload_kbps = x;
        }
        n.host_pattern = if hp.trim().is_empty() {
            "*".into()
        } else {
            hp.trim().into()
        };
        n.device_id = dev.trim().into();
        cx.notify();
    }

    fn choose_file(&mut self, cx: &mut Context<Self>) {
        let Some((RuleList::MapLocal, id)) = self.open.clone() else {
            return;
        };
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose response file".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = cx.background_executor().spawn({
                let path = path.clone();
                async move { std::fs::read(&path) }
            });
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(bytes) => {
                        let file_name = path
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if let Some(rule) = this
                            .config
                            .as_mut()
                            .and_then(|c| c.map_local_rules.iter_mut().find(|r| r.id == id))
                        {
                            rule.body_base64 = ui::base64_encode(&bytes);
                            if !rule
                                .headers
                                .iter()
                                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                            {
                                rule.headers.push((
                                    "Content-Type".into(),
                                    content_type_for(&file_name).into(),
                                ));
                            }
                            rule.file_name = Some(file_name);
                        }
                    }
                    Err(e) => this.error = format!("Could not read the file: {e}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_rule_list(
        &mut self,
        list: RuleList,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        let query = ui::value_of(&self.inputs.query, cx);
        let rows = rule_rows(&config, list);
        let total = rows.len();
        // `TrafficRules.tsx:69`: a one-line lead; the long intro lives in the info tooltip.
        let lead = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(ui::muted(
                "Top to bottom · bypassed while capture is paused",
                &p,
            ))
            .child(
                div()
                    .id("rule-info")
                    .flex_none()
                    .cursor_pointer()
                    .tooltip_text(list.intro())
                    .child(ui::icon(IconName::Info, 13.0, p.muted)),
            );
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .min_w(px(0.0))
            .child(lead);
        let groups = groups(&rows);
        if !groups.is_empty() {
            let mut bar = div()
                .flex()
                .flex_wrap()
                .gap(px(6.0))
                .items_center()
                .child(ui::muted("Groups", &p));
            for group in groups {
                let enabled = rows
                    .iter()
                    .filter(|r| r.group.as_deref() == Some(group.as_str()))
                    .all(|r| r.enabled);
                let g = group.clone();
                bar = bar.child(
                    Checkbox::new(SharedString::from(format!("group-{group}")))
                        .label(group.clone())
                        .checked(enabled)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            if let Some(c) = this.config.as_mut() {
                                set_group_enabled(c, list, &g, *checked);
                            }
                            cx.notify();
                        })),
                );
            }
            col = col.child(bar);
        }
        col = col.child(
            div()
                .flex()
                .gap(px(8.0))
                .items_center()
                .child(div().flex_1().child(Input::new(&self.inputs.query)))
                .child(
                    Button::new("rule-add")
                        .label("Add rule")
                        .px(px(12.0))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let Some(c) = this.config.as_mut() else {
                                return;
                            };
                            let id = add_rule(c, list);
                            this.open_rule(list, Some(id), window, cx);
                        })),
                ),
        );
        let visible: Vec<(usize, RuleRow)> = rows
            .into_iter()
            .enumerate()
            .filter(|(_, r)| {
                ui::matches_list_search(
                    &query,
                    &[
                        &r.name,
                        &r.pattern,
                        &r.method,
                        r.group.as_deref().unwrap_or(""),
                    ],
                )
            })
            .collect();
        if total == 0 {
            col = col.child(tool_empty(IconName::FileInput, list.empty_label(), &p));
        } else if visible.is_empty() {
            col = col.child(tool_empty(IconName::Search, "No match", &p));
        }
        for (index, row) in visible {
            let open = self
                .open
                .as_ref()
                .is_some_and(|(l, id)| *l == list && *id == row.id);
            let (id1, id2, id3) = (row.id.clone(), row.id.clone(), row.id.clone());
            let first = index == 0;
            let last = index + 1 >= total;
            let mut card = ui::card(&p).min_w(px(0.0)).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .min_w(px(0.0))
                    .child(
                        Checkbox::new(SharedString::from(format!("rule-on-{}", row.id)))
                            .checked(row.enabled)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                if let Some(c) = this.config.as_mut() {
                                    set_rule_enabled(c, list, &id1, *checked);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("rule-toggle-{}", row.id)))
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .flex()
                            .gap(px(8.0))
                            .items_center()
                            .cursor_pointer()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(p.muted.to_hsla())
                                    .child(if open { "▾" } else { "▸" }),
                            )
                            .child(
                                div()
                                    .min_w(px(40.0))
                                    .max_w(px(200.0))
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(row.name.clone()),
                            )
                            // `lab.css:71`: the pattern shrinks and ellipsizes instead of running
                            // behind the summary chip.
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .overflow_hidden()
                                    .truncate()
                                    .text_size(px(11.0))
                                    .text_color(p.muted.to_hsla())
                                    .child(SharedString::from(format!(
                                        "{} {}",
                                        row.method, row.pattern
                                    ))),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let next = if this.open.as_ref().is_some_and(|(_, id)| *id == id2) {
                                    None
                                } else {
                                    Some(id2.clone())
                                };
                                this.open_rule(list, next, window, cx);
                            })),
                    )
                    // `lab.css:152`: the summary chip hides in a narrow tools body.
                    .when(!compact, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .max_w(px(220.0))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(ui::chip(row.summary.clone(), p.accent, &p)),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("rule-up-{}", row.id)))
                            .label("↑")
                            .small()
                            .disabled(first)
                            .when(!first, |b| b.cursor_pointer())
                            .tooltip("Move up")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(c) = this.config.as_mut() {
                                    move_rule(c, list, index, -1);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("rule-down-{}", row.id)))
                            .label("↓")
                            .small()
                            .disabled(last)
                            .when(!last, |b| b.cursor_pointer())
                            .tooltip("Move down")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(c) = this.config.as_mut() {
                                    move_rule(c, list, index, 1);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("rule-del-{}", row.id)))
                            .label("Delete")
                            .small()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(c) = this.config.as_mut() {
                                    remove_rule(c, list, &id3);
                                }
                                if this.open.as_ref().is_some_and(|(_, id)| *id == id3) {
                                    this.open = None;
                                }
                                cx.notify();
                            })),
                    ),
            );
            if open {
                card = card.child(self.render_editor(list, &config, &row.id, cx));
            }
            col = col.child(card);
        }
        col.into_any_element()
    }

    fn render_editor(
        &mut self,
        list: RuleList,
        config: &TrafficRulesConfig,
        id: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let i = &self.inputs;
        let common = vec![
            ui::field("Name", Input::new(&i.name), &p).into_any_element(),
            ui::field("Method", Input::new(&i.method), &p).into_any_element(),
            ui::field("URL pattern", Input::new(&i.pattern), &p).into_any_element(),
        ];
        let mut col = div().flex().flex_col().gap(px(8.0)).pt(px(6.0));
        match list {
            RuleList::MapLocal => {
                let rule = config.map_local_rules.iter().find(|r| r.id == id).cloned();
                let mut fields = common;
                fields.push(ui::field("Status code", Input::new(&i.status), &p).into_any_element());
                let file = rule
                    .as_ref()
                    .and_then(|r| r.file_name.clone())
                    .unwrap_or_else(|| "No file chosen".into());
                let size = rule
                    .as_ref()
                    .map(|r| r.body_base64.len() * 3 / 4)
                    .unwrap_or(0);
                col = col
                    .child(ui::h3("Local response", &p))
                    .child(ui::grid(fields))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("map-local-file")
                                    .label("Choose response file…")
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
                            )
                            .child(ui::muted(
                                format!("{file} · {}", ui::format_bytes(size)),
                                &p,
                            )),
                    )
                    .child(ui::field(
                        "Response headers",
                        div().h(px(140.0)).flex_none().overflow_hidden().child(
                            editor_support::wrap_editor(
                                &i.headers,
                                Editor::new(&i.headers)
                                    .h(px(140.0))
                                    .aria_label("Response headers"),
                                self.parent_scroll.clone(),
                            ),
                        ),
                        &p,
                    ));
            }
            RuleList::MapRemote => {
                let rule = config.map_remote_rules.iter().find(|r| r.id == id).cloned();
                let scheme = rule
                    .as_ref()
                    .map(|r| r.scheme.clone())
                    .unwrap_or_else(|| "https".into());
                let rid = id.to_string();
                let mut fields = common;
                fields.push(ui::field("Group", Input::new(&i.group), &p).into_any_element());
                fields.push(ui::field("Host", Input::new(&i.host), &p).into_any_element());
                fields.push(ui::field("Port", Input::new(&i.port), &p).into_any_element());
                fields
                    .push(ui::field("Path from", Input::new(&i.path_from), &p).into_any_element());
                fields.push(ui::field("Path to", Input::new(&i.path_to), &p).into_any_element());
                let scheme_buttons =
                    ["http", "https"]
                        .into_iter()
                        .fold(div().flex().gap(px(4.0)), |d, s| {
                            let rid = rid.clone();
                            d.child(
                                Button::new(SharedString::from(format!("scheme-{s}")))
                                    .label(s)
                                    .small()
                                    .selected(scheme == s)
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(r) = this.config.as_mut().and_then(|c| {
                                            c.map_remote_rules.iter_mut().find(|r| r.id == rid)
                                        }) {
                                            r.scheme = s.into();
                                        }
                                        cx.notify();
                                    })),
                            )
                        });
                col = col
                    .child(ui::grid(fields))
                    .child(ui::field("Scheme", scheme_buttons, &p));
            }
            RuleList::Rewrite => {
                let rule = config.rewrite_rules.iter().find(|r| r.id == id).cloned();
                let phase = rule
                    .as_ref()
                    .map(|r| r.phase.clone())
                    .unwrap_or_else(|| "response".into());
                let op = rule
                    .as_ref()
                    .and_then(|r| r.header_ops.as_ref())
                    .and_then(|o| o.first())
                    .map(|o| o.op.clone())
                    .unwrap_or_else(|| "set".into());
                let mut fields = common;
                fields.push(ui::field("Group", Input::new(&i.group), &p).into_any_element());
                fields.push(ui::field("Status code", Input::new(&i.status), &p).into_any_element());
                fields.push(ui::field("Header", Input::new(&i.header_name), &p).into_any_element());
                fields.push(
                    ui::field("Header value", Input::new(&i.header_value), &p).into_any_element(),
                );
                fields.push(ui::field("Find in body", Input::new(&i.find), &p).into_any_element());
                fields.push(ui::field("With", Input::new(&i.replace), &p).into_any_element());
                let rid = id.to_string();
                let phase_buttons = [("request", "Request"), ("response", "Response")]
                    .into_iter()
                    .fold(div().flex().gap(px(4.0)), |d, (key, label)| {
                        let rid = rid.clone();
                        d.child(
                            Button::new(SharedString::from(format!("phase-{key}")))
                                .label(label)
                                .small()
                                .selected(phase == key)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(r) = this.config.as_mut().and_then(|c| {
                                        c.rewrite_rules.iter_mut().find(|r| r.id == rid)
                                    }) {
                                        r.phase = key.into();
                                    }
                                    cx.notify();
                                })),
                        )
                    });
                let action_buttons = [("set", "Set"), ("remove", "Remove")].into_iter().fold(
                    div().flex().gap(px(4.0)),
                    |d, (key, label)| {
                        let rid = rid.clone();
                        d.child(
                            Button::new(SharedString::from(format!("op-{key}")))
                                .label(label)
                                .small()
                                .selected(op == key)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(r) = this.config.as_mut().and_then(|c| {
                                        c.rewrite_rules.iter_mut().find(|r| r.id == rid)
                                    }) {
                                        let ops = r.header_ops.get_or_insert_with(Vec::new);
                                        if ops.is_empty() {
                                            ops.push(HeaderOp {
                                                op: key.into(),
                                                name: "x-streamglass".into(),
                                                value: None,
                                            });
                                        }
                                        ops[0].op = key.into();
                                        if key == "remove" {
                                            ops[0].value = None;
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                    },
                );
                col = col
                    .child(
                        div()
                            .flex()
                            .gap(px(16.0))
                            .child(ui::field("Apply to", phase_buttons, &p))
                            .child(ui::field("Action", action_buttons, &p)),
                    )
                    .child(ui::grid(fields));
            }
            RuleList::Block => {
                let rule = config.block_rules.iter().find(|r| r.id == id).cloned();
                let action = rule
                    .as_ref()
                    .map(|r| r.action.clone())
                    .unwrap_or_else(|| "respond".into());
                let rid = id.to_string();
                let mut fields = common;
                fields.push(ui::field("Group", Input::new(&i.group), &p).into_any_element());
                let action_buttons = [("respond", "Respond"), ("close", "Close connection")]
                    .into_iter()
                    .fold(div().flex().gap(px(4.0)), |d, (key, label)| {
                        let rid = rid.clone();
                        d.child(
                            Button::new(SharedString::from(format!("block-{key}")))
                                .label(label)
                                .small()
                                .selected(action == key)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(r) = this.config.as_mut().and_then(|c| {
                                        c.block_rules.iter_mut().find(|r| r.id == rid)
                                    }) {
                                        r.action = key.into();
                                    }
                                    cx.notify();
                                })),
                        )
                    });
                col = col
                    .child(ui::grid(fields))
                    .child(ui::field("Action", action_buttons, &p));
                if action == "respond" {
                    col = col
                        .child(div().w(px(160.0)).child(ui::field(
                            "Status code",
                            Input::new(&i.status),
                            &p,
                        )))
                        .child(ui::field(
                            "Response text",
                            div().h(px(120.0)).flex_none().overflow_hidden().child(
                                editor_support::wrap_editor(
                                    &i.body,
                                    Editor::new(&i.body)
                                        .h(px(120.0))
                                        .aria_label("Response text"),
                                    self.parent_scroll.clone(),
                                ),
                            ),
                            &p,
                        ));
                }
            }
        }
        col.into_any_element()
    }

    fn render_network(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(network) = self.config.as_ref().map(|c| c.network.clone()) else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        if !self.network_inputs_loaded {
            self.load_network_inputs(window, cx);
        }
        let current = matching_preset(&network);
        let active_label = current
            .and_then(|k| PRESETS.iter().find(|p| p.0 == k))
            .map(|p| p.1)
            .unwrap_or("Custom");
        // `TrafficTools.tsx:55`: `● Active/Inactive` + what is being throttled.
        let status =
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().flex_none().w(px(8.0)).h(px(8.0)).rounded_full().bg(
                    if network.enabled {
                        p.q_ok.to_hsla()
                    } else {
                        p.muted.opacity(0.6).to_hsla()
                    },
                ))
                .child(ui::strong(if network.enabled {
                    "Active"
                } else {
                    "Inactive"
                }))
                .child(ui::muted(
                    if network.enabled {
                        format!(
                            "Throttling {} · {active_label}",
                            if network.host_pattern.trim().is_empty() || network.host_pattern == "*"
                            {
                                "all hosts"
                            } else {
                                network.host_pattern.as_str()
                            }
                        )
                    } else {
                        "Off".to_string()
                    },
                    &p,
                ));
        // Pill-shaped presets (`.tt-chip`), pressed state uses the selection tokens.
        let pill_chip = |id: SharedString,
                         label: &'static str,
                         pressed: bool,
                         p: &crate::theme::StreamglassPalette| {
            div()
                .id(id)
                .flex_none()
                .px(px(10.0))
                .py(px(3.0))
                .rounded(px(crate::theme::radii::PILL))
                .border_1()
                .border_color(if pressed {
                    p.selection_border.to_hsla()
                } else {
                    p.line_strong.to_hsla()
                })
                .text_size(px(11.0))
                .whitespace_nowrap()
                .cursor_pointer()
                .when(pressed, |d| {
                    d.bg(p.selection.to_hsla())
                        .text_color(p.selection_text.to_hsla())
                })
                .when(!pressed, |d| d.hover(|s| s.bg(p.hover.to_hsla())))
                .child(label)
        };
        let mut chips = div().flex().flex_wrap().gap(px(6.0));
        for (key, label, ..) in PRESETS {
            chips = chips.child(
                pill_chip(
                    SharedString::from(format!("preset-{key}")),
                    label,
                    current == Some(key),
                    &p,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(c) = this.config.as_mut() {
                        apply_preset(&mut c.network, key);
                    }
                    this.load_network_inputs(window, cx);
                    cx.notify();
                })),
            );
        }
        if current.is_none() {
            chips = chips.child(
                div()
                    .flex_none()
                    .px(px(10.0))
                    .py(px(3.0))
                    .rounded(px(crate::theme::radii::PILL))
                    .border_1()
                    .border_dashed()
                    .border_color(p.selection_border.to_hsla())
                    .bg(p.selection.to_hsla())
                    .text_color(p.selection_text.to_hsla())
                    .text_size(px(11.0))
                    .child("Custom"),
            );
        }
        let i = &self.inputs;
        // `fieldset > legend`: a bordered card with vertically stacked fields.
        ui::card(&p)
            .gap(px(10.0))
            .child(
                div()
                    .text_size(px(11.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted.to_hsla())
                    .child("Network profile"),
            )
            .child(status)
            .child(chips)
            .child(
                Checkbox::new("network-enabled")
                    .label("Enable network profile")
                    .checked(network.enabled)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let Some(c) = this.config.as_mut() {
                            c.network.enabled = *checked;
                        }
                        cx.notify();
                    })),
            )
            .child(ui::field("Delay (ms)", Input::new(&i.delay), &p))
            .child(ui::field("Download (Kbps)", Input::new(&i.download), &p))
            .child(ui::field("Upload (Kbps)", Input::new(&i.upload), &p))
            .child(ui::field("Host pattern", Input::new(&i.host_pattern), &p))
            .child(ui::field("Device ID", Input::new(&i.device), &p))
            .into_any_element()
    }
}

impl Render for TrafficToolsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        // `lab.css:152` (`@container labbody (max-width: 560px)`): the tools body is the window
        // minus the navigation column and its 14px padding.
        let nav = if window.viewport_size().width <= px(760.0) {
            metrics::TOOLS_NAV_WIDTH_COMPACT
        } else {
            metrics::TOOLS_NAV_WIDTH
        };
        let compact = zoom::logical(window.viewport_size().width) - nav - 28.0 <= 560.0;
        let body = match RuleList::for_tool(self.tool) {
            Some(list) => self.render_rule_list(list, compact, cx),
            None => self.render_network(window, cx),
        };
        let dirty = self.is_dirty();
        let action_disabled = self.busy || !dirty;
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .when(!self.error.is_empty(), |d| {
                d.child(ui::error_text(self.error.clone(), &p))
            })
            .when(!self.notice.is_empty(), |d| {
                d.child(ui::notice_text(self.notice.clone(), &p))
            })
            .child(body)
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .items_center()
                    .child(
                        Button::new("traffic-save")
                            .primary()
                            .px(px(14.0))
                            .label(if self.busy {
                                "Saving…"
                            } else if matches!(
                                self.tool,
                                ToolId::MapLocal | ToolId::NetworkConditioner
                            ) {
                                "Save traffic settings"
                            } else {
                                "Save"
                            })
                            .disabled(action_disabled)
                            .when(!action_disabled, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    // Electron has no Revert; here it only appears once there is something to discard.
                    .when(dirty, |d| {
                        d.child(
                            Button::new("traffic-revert")
                                .px(px(14.0))
                                .label("Revert")
                                .disabled(self.busy)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.config = this.baseline.clone();
                                    this.network_inputs_loaded = false;
                                    this.open = None;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(dirty, |d| {
                        d.child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.q_warn.to_hsla())
                                .child("Unsaved changes"),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_add_remove_and_groups() {
        let mut c = TrafficRulesConfig::default();
        let a = add_rule(&mut c, RuleList::Block);
        let b = add_rule(&mut c, RuleList::Block);
        assert!(move_rule(&mut c, RuleList::Block, 1, -1));
        assert_eq!(c.block_rules[0].id, b);
        assert!(!move_rule(&mut c, RuleList::Block, 0, -1));
        assert!(!move_rule(&mut c, RuleList::Block, 1, 1));
        c.block_rules[0].group = Some("staging".into());
        c.block_rules[1].group = Some("staging".into());
        assert_eq!(
            set_group_enabled(&mut c, RuleList::Block, "staging", true),
            2
        );
        assert!(c.block_rules.iter().all(|r| r.enabled));
        assert_eq!(groups(&rule_rows(&c, RuleList::Block)), vec!["staging"]);
        remove_rule(&mut c, RuleList::Block, &a);
        assert_eq!(c.block_rules.len(), 1);
    }

    #[test]
    fn presets_round_trip() {
        let mut n = NetworkConditioner::default();
        assert!(apply_preset(&mut n, "slow-3g"));
        assert_eq!(
            (n.delay_ms, n.download_kbps, n.upload_kbps, n.enabled),
            (400, 400, 100, true)
        );
        assert_eq!(matching_preset(&n), Some("slow-3g"));
        n.delay_ms = 401;
        assert_eq!(matching_preset(&n), None);
        assert!(apply_preset(&mut n, "none") && !n.enabled);
        assert!(!apply_preset(&mut n, "5g"));
    }

    #[test]
    fn summaries_and_content_types() {
        let mut c = TrafficRulesConfig::default();
        add_rule(&mut c, RuleList::Rewrite);
        add_rule(&mut c, RuleList::MapRemote);
        assert_eq!(
            rule_rows(&c, RuleList::Rewrite)[0].summary,
            "Response · Set x-streamglass"
        );
        assert_eq!(
            rule_rows(&c, RuleList::MapRemote)[0].summary,
            "→ https://staging.example.com"
        );
        assert_eq!(content_type_for("orders.JSON"), "application/json");
        assert_eq!(content_type_for("blob"), "application/octet-stream");
    }
}
