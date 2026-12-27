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
use gpui_kit::component::list::ListState;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _, Size};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Toggled, Window, div,
};
use streamglass_core::{
    BlockRule, HeaderOp, MapLocalRule, MapRemoteRule, NetworkConditioner, RewriteRule,
    TrafficRulesConfig,
};

use super::tools_window::tool_empty_card;
use super::ui;
use crate::bridge::ToolId;
use crate::components::TooltipText as _;
use crate::components::dropdown::{
    MethodListDelegate, method_input, method_list_state, method_value_from_label,
};
use crate::components::editor_support;
use crate::components::motion::{fade_in, rotating_chevron};
use crate::components::text_field;
use crate::components::{confirm_in_window, focusable_button};
use crate::theme::{BannerTone, StreamglassPalette, metrics, motion, radii, space, typography};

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
            Self::MapLocal => "No Map Local rules yet",
            Self::MapRemote => "No Map Remote rules yet",
            Self::Rewrite => "No Rewrite rules yet",
            Self::Block => "No Block rules yet",
        }
    }
    fn icon(self) -> IconName {
        match self {
            Self::MapLocal => IconName::FileInput,
            Self::MapRemote => IconName::ArrowLeftRight,
            Self::Rewrite => IconName::Pencil,
            Self::Block => IconName::Ban,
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

/// Engine-matching range validation for status codes (Map Local / Rewrite: 200..=599, Block: 400..=599).
#[must_use]
pub fn validate_status_code(
    raw: &str,
    min: u16,
    max: u16,
    optional: bool,
) -> Result<Option<u16>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return if optional {
            Ok(None)
        } else {
            Err(format!("Enter a number from {min} to {max}."))
        };
    }
    match trimmed.parse::<u16>() {
        Ok(code) if (min..=max).contains(&code) => Ok(Some(code)),
        _ => Err(format!("Enter a number from {min} to {max}.")),
    }
}

/// Engine-matching validation for optional TCP port numbers (1..=65535).
#[must_use]
pub fn validate_optional_port(raw: &str) -> Result<Option<u16>, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match trimmed.parse::<u16>() {
        Ok(port) if port >= 1 => Ok(Some(port)),
        _ => Err("Enter a port from 1 to 65535."),
    }
}

/// Engine-matching range validation for numeric network conditioner fields.
#[must_use]
pub fn validate_u64_range(raw: &str, min: u64, max: u64) -> Result<u64, String> {
    let trimmed = raw.trim();
    match trimmed.parse::<u64>() {
        Ok(val) if (min..=max).contains(&val) => Ok(val),
        _ => Err(format!("Enter a number from {min} to {max}.")),
    }
}

/// Whether `tool`'s section differs between `config` and `baseline`.
#[must_use]
pub fn tool_section_dirty(
    config: &TrafficRulesConfig,
    baseline: &TrafficRulesConfig,
    tool: ToolId,
) -> bool {
    match tool {
        ToolId::MapLocal => config.map_local_rules != baseline.map_local_rules,
        ToolId::MapRemote => config.map_remote_rules != baseline.map_remote_rules,
        ToolId::Rewrite => config.rewrite_rules != baseline.rewrite_rules,
        ToolId::Block => config.block_rules != baseline.block_rules,
        ToolId::NetworkConditioner => config.network != baseline.network,
        _ => false,
    }
}

/// Restore only `tool`'s section in `config` from `baseline`.
pub fn revert_tool_section(
    config: &mut TrafficRulesConfig,
    baseline: &TrafficRulesConfig,
    tool: ToolId,
) {
    match tool {
        ToolId::MapLocal => config.map_local_rules = baseline.map_local_rules.clone(),
        ToolId::MapRemote => config.map_remote_rules = baseline.map_remote_rules.clone(),
        ToolId::Rewrite => config.rewrite_rules = baseline.rewrite_rules.clone(),
        ToolId::Block => config.block_rules = baseline.block_rules.clone(),
        ToolId::NetworkConditioner => config.network = baseline.network.clone(),
        _ => {}
    }
}

#[derive(Default)]
struct ValidationErrors {
    status: Option<String>,
    port: Option<String>,
    delay: Option<String>,
    download: Option<String>,
    upload: Option<String>,
}

impl ValidationErrors {
    fn has_any(&self) -> bool {
        self.status.is_some()
            || self.port.is_some()
            || self.delay.is_some()
            || self.download.is_some()
            || self.upload.is_some()
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

struct EditorInputs {
    name: Entity<InputState>,
    method: Entity<InputState>,
    method_list: Entity<ListState<MethodListDelegate>>,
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
    validation: ValidationErrors,
    loading_editor: bool,
    network_inputs_loaded: bool,
    external_footer: bool,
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
        let method = ui::input(window, cx, "* (any)", "");
        let method_list = method_list_state(&method, window, cx);
        let inputs = EditorInputs {
            name: ui::input(window, cx, "Name", ""),
            method,
            method_list,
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
            replace: ui::input(window, cx, "Replace with", ""),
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
            validation: ValidationErrors::default(),
            loading_editor: false,
            network_inputs_loaded: false,
            external_footer: false,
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

    /// Tell the panel that `ToolsWindow` renders [`Self::render_footer`] outside the scroll area.
    pub fn set_external_footer(&mut self, external: bool) {
        self.external_footer = external;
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

    /// Whether a specific traffic tool section differs from the saved baseline.
    #[must_use]
    pub fn is_tool_dirty(&self, tool: ToolId) -> bool {
        match (self.config.as_ref(), self.baseline.as_ref()) {
            (Some(c), Some(b)) => tool_section_dirty(c, b, tool),
            _ => false,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.busy
    }

    /// The tool to show while unsaved edits are saved on close: the one with an invalid value,
    /// otherwise the first one with changes.
    pub(super) fn unsaved_tool(&self) -> Option<ToolId> {
        let v = &self.validation;
        if v.delay.is_some() || v.download.is_some() || v.upload.is_some() {
            return Some(ToolId::NetworkConditioner);
        }
        let tools = [
            ToolId::MapLocal,
            ToolId::MapRemote,
            ToolId::Rewrite,
            ToolId::Block,
            ToolId::NetworkConditioner,
        ];
        if (v.status.is_some() || v.port.is_some())
            && let Some((list, _)) = &self.open
        {
            return tools
                .into_iter()
                .find(|t| RuleList::for_tool(*t) == Some(*list));
        }
        tools.into_iter().find(|t| self.is_tool_dirty(*t))
    }

    /// Save every section before the window closes. Returns `false` (with the reason on screen)
    /// when an invalid value blocks saving.
    pub(super) fn save_on_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.validation.has_any() {
            self.error = "Fix the invalid value before saving.".into();
            cx.notify();
            return false;
        }
        self.save(cx);
        true
    }

    /// Discard unsaved edits across all traffic sections.
    pub fn discard_draft(&mut self, cx: &mut Context<Self>) {
        if let Some(baseline) = self.baseline.clone() {
            self.config = Some(baseline);
            self.network_inputs_loaded = false;
            self.open = None;
            self.validation = ValidationErrors::default();
            self.error.clear();
            self.notice.clear();
            cx.notify();
        }
    }

    fn revert_current_section(&mut self, cx: &mut Context<Self>) {
        let tool = self.tool;
        if let (Some(config), Some(baseline)) = (self.config.as_mut(), self.baseline.as_ref()) {
            revert_tool_section(config, baseline, tool);
        }
        if tool == ToolId::NetworkConditioner {
            self.network_inputs_loaded = false;
            self.validation.delay = None;
            self.validation.download = None;
            self.validation.upload = None;
        } else if let Some(list) = RuleList::for_tool(tool)
            && self.open.as_ref().is_some_and(|(l, _)| *l == list)
        {
            self.open = None;
            self.validation.status = None;
            self.validation.port = None;
        }
        self.notice.clear();
        self.error.clear();
        cx.notify();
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
        if self.validation.has_any() {
            return;
        }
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
        self.validation.status = None;
        self.validation.port = None;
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
        self.notice.clear();
        let method = method_value_from_label(&method).to_uppercase();
        self.validation.status = None;
        self.validation.port = None;
        match list {
            RuleList::MapLocal => {
                if let Some(r) = config.map_local_rules.iter_mut().find(|r| r.id == id) {
                    r.name = name;
                    r.method = method;
                    r.pattern = pattern;
                    match validate_status_code(&status, 200, 599, false) {
                        Ok(Some(s)) => r.status_code = s,
                        Ok(None) => {}
                        Err(msg) => self.validation.status = Some(msg),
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
                    match validate_optional_port(&port) {
                        Ok(p) => r.port = p,
                        Err(msg) => self.validation.port = Some(msg.to_string()),
                    }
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
                    match validate_status_code(&status, 200, 599, true) {
                        Ok(s) => r.status_code = s,
                        Err(msg) => self.validation.status = Some(msg),
                    }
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
                    if r.action == "respond" {
                        match validate_status_code(&status, 400, 599, false) {
                            Ok(Some(s)) => r.status_code = s,
                            Ok(None) => {}
                            Err(msg) => self.validation.status = Some(msg),
                        }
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
        self.notice.clear();
        self.validation.delay = None;
        self.validation.download = None;
        self.validation.upload = None;
        match validate_u64_range(&d, 0, 60_000) {
            Ok(x) => n.delay_ms = x as u32,
            Err(msg) => self.validation.delay = Some(msg),
        }
        match validate_u64_range(&down, 0, 10_000_000) {
            Ok(x) => n.download_kbps = x,
            Err(msg) => self.validation.download = Some(msg),
        }
        match validate_u64_range(&up, 0, 10_000_000) {
            Ok(x) => n.upload_kbps = x,
            Err(msg) => self.validation.upload = Some(msg),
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass", &p).into_any_element();
        };
        let query = ui::value_of(&self.inputs.query, cx);
        let filtering = !query.trim().is_empty();
        let rows = rule_rows(&config, list);
        let total = rows.len();
        let enabled_count = rows.iter().filter(|r| r.enabled).count();
        let lead = div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .child(ui::muted(
                "Matched top to bottom · bypassed while capture is paused",
                &p,
            ))
            .child(
                ui::icon_button(
                    "rule-info",
                    IconName::Info,
                    metrics::CONTROL_SM,
                    metrics::ICON_MD,
                    p.muted,
                    "About this rule list",
                    &p,
                )
                .tooltip_text(list.intro()),
            )
            .when(total > 0, |d| {
                d.child(div().flex_1())
                    .child(ui::muted(format!("{enabled_count} of {total} enabled"), &p))
            });
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .min_w(px(0.0))
            .child(lead);
        let groups = groups(&rows);
        if !groups.is_empty() {
            let mut bar = div()
                .flex()
                .flex_wrap()
                .gap(px(space::MD))
                .items_center()
                .px(px(space::MD))
                .py(px(space::SM))
                .rounded(px(radii::CARD))
                .bg(p.panel.to_hsla())
                .border_1()
                .border_color(p.line_subtle.to_hsla())
                .child(ui::muted("Groups", &p));
            for group in groups {
                let mut group_total = 0usize;
                let mut group_enabled = 0usize;
                for r in rows
                    .iter()
                    .filter(|r| r.group.as_deref() == Some(group.as_str()))
                {
                    group_total += 1;
                    if r.enabled {
                        group_enabled += 1;
                    }
                }
                let all_enabled = group_total > 0 && group_enabled == group_total;
                let mixed = group_enabled > 0 && group_enabled < group_total;
                let g = group.clone();
                bar = bar.child(
                    Checkbox::new(SharedString::from(format!("group-{group}")))
                        .label(format!("{group} ({group_enabled}/{group_total})"))
                        .checked(all_enabled)
                        .indeterminate(mixed)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            if let Some(c) = this.config.as_mut() {
                                set_group_enabled(c, list, &g, *checked);
                                this.notice.clear();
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
                .gap(px(space::MD))
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(Input::new(&self.inputs.query)),
                )
                .child(
                    Button::new("rule-add")
                        .icon(IconName::Plus)
                        .label("Add rule")
                        .px(px(space::LG))
                        .when(total == 0, |b| b.primary())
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
            col = col.child(tool_empty_card(
                list.icon(),
                list.empty_label(),
                list.intro(),
                Some(
                    Button::new("rule-empty-add")
                        .primary()
                        .icon(IconName::Plus)
                        .label("Add rule")
                        .px(px(space::LG))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let Some(c) = this.config.as_mut() else {
                                return;
                            };
                            let id = add_rule(c, list);
                            this.open_rule(list, Some(id), window, cx);
                        }))
                        .into_any_element(),
                ),
                &p,
            ));
        } else if visible.is_empty() {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(space::MD))
                    .text_center()
                    .p(px(space::XXL))
                    .rounded(px(radii::CARD))
                    .border_1()
                    .border_color(p.line_subtle.to_hsla())
                    .bg(p.panel.to_hsla())
                    .child(ui::icon(IconName::Search, 20.0, p.muted))
                    .child(ui::muted(
                        format!("No rules matching “{}”", query.trim()),
                        &p,
                    ))
                    .child(
                        Button::new("rule-clear-search")
                            .small()
                            .label("Clear search")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                ui::set_input(&this.inputs.query, "", window, cx);
                                cx.notify();
                            })),
                    ),
            );
        }
        for (index, row) in visible {
            let open = self
                .open
                .as_ref()
                .is_some_and(|(l, id)| *l == list && *id == row.id);
            let (id1, id2, id3, del_name) = (
                row.id.clone(),
                row.id.clone(),
                row.id.clone(),
                row.name.clone(),
            );
            let first = index == 0;
            let last = index + 1 >= total;
            let up_disabled = first || filtering;
            let down_disabled = last || filtering;
            let chev = rotating_chevron(
                SharedString::from(format!("rule-chev-{}", row.id)),
                open,
                metrics::ICON_SM,
                p.muted,
                window,
                cx,
            );
            let mut card = ui::card(&p)
                .min_w(px(0.0))
                .when(open, |d| {
                    d.border_color(p.accent.mix(p.line, 45.0).to_hsla())
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .min_w(px(0.0))
                        .child(
                            Switch::new(SharedString::from(format!("rule-on-{}", row.id)))
                                .small()
                                .checked(row.enabled)
                                .accessibility_label(format!(
                                    "{} {}",
                                    if row.enabled { "Disable" } else { "Enable" },
                                    row.name
                                ))
                                .tooltip(if row.enabled {
                                    "Disable rule"
                                } else {
                                    "Enable rule"
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    if let Some(c) = this.config.as_mut() {
                                        set_rule_enabled(c, list, &id1, *checked);
                                        this.notice.clear();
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
                                .gap(px(space::MD))
                                .items_center()
                                .px(px(space::XS))
                                .py(px(space::XXS))
                                .rounded(px(radii::BADGE))
                                .hover(|s| s.bg(p.hover.to_hsla()))
                                .cursor_pointer()
                                .child(div().flex_none().child(chev))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("rule-name-{}", row.id)))
                                        .flex_shrink(1.0)
                                        .min_w(px(0.0))
                                        .truncate()
                                        .tooltip_text(row.name.clone())
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if row.enabled {
                                            p.text.to_hsla()
                                        } else {
                                            p.muted.to_hsla()
                                        })
                                        .child(row.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .overflow_hidden()
                                        .truncate()
                                        .text_size(px(typography::H3))
                                        .text_color(if row.enabled {
                                            p.text_secondary.to_hsla()
                                        } else {
                                            p.muted.to_hsla()
                                        })
                                        .child(SharedString::from(format!(
                                            "{} {}",
                                            row.method, row.pattern
                                        ))),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let next = if this
                                        .open
                                        .as_ref()
                                        .is_some_and(|(l, id)| *l == list && *id == id2)
                                    {
                                        None
                                    } else {
                                        Some(id2.clone())
                                    };
                                    this.open_rule(list, next, window, cx);
                                })),
                        )
                        .when(!compact, |d| {
                            d.child(
                                ui::chip(
                                    row.summary.clone(),
                                    if row.enabled { p.accent } else { p.muted },
                                    &p,
                                )
                                .id(SharedString::from(format!("rule-summary-{}", row.id)))
                                .flex_shrink(1.0)
                                .min_w(px(0.0))
                                .max_w(px(220.0))
                                .truncate()
                                .tooltip_text(row.summary.clone()),
                            )
                        })
                        .child(
                            Button::new(SharedString::from(format!("rule-up-{}", row.id)))
                                .icon(IconName::ArrowUp)
                                .small()
                                .ghost()
                                .disabled(up_disabled)
                                .when(!up_disabled, |b| b.cursor_pointer())
                                .accessibility_label("Move up")
                                .tooltip(if filtering {
                                    "Clear search to reorder rules"
                                } else {
                                    "Move up (higher priority)"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(c) = this.config.as_mut() {
                                        move_rule(c, list, index, -1);
                                        this.notice.clear();
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("rule-down-{}", row.id)))
                                .icon(IconName::ArrowDown)
                                .small()
                                .ghost()
                                .disabled(down_disabled)
                                .when(!down_disabled, |b| b.cursor_pointer())
                                .accessibility_label("Move down")
                                .tooltip(if filtering {
                                    "Clear search to reorder rules"
                                } else {
                                    "Move down (lower priority)"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(c) = this.config.as_mut() {
                                        move_rule(c, list, index, 1);
                                        this.notice.clear();
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("rule-del-{}", row.id)))
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .accessibility_label("Delete rule")
                                .tooltip("Delete rule")
                                .on_click(cx.listener(move |_this, _, window, cx| {
                                    let detail = format!("Remove “{del_name}” from this list? Changes apply after Save.");
                                    let answer = confirm_in_window(
                                        "Delete rule?",
                                        Some(&detail),
                                        "Delete",
                                        true,
                                        window,
                                        cx,
                                    );
                                    let id = id3.clone();
                                    cx.spawn(async move |this, cx| {
                                        if answer.await {
                                            let _ = this.update(cx, |this, cx| {
                                                if let Some(c) = this.config.as_mut() {
                                                    remove_rule(c, list, &id);
                                                }
                                                if this.open.as_ref().is_some_and(|(_, oid)| oid == &id) {
                                                    this.open = None;
                                                }
                                                this.notice.clear();
                                                cx.notify();
                                            });
                                        }
                                    })
                                    .detach();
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
        let validated_input = |input: &Entity<InputState>,
                               err: Option<&String>,
                               p: &StreamglassPalette|
         -> AnyElement {
            let mut el = text_field(input, &p);
            if err.is_some() {
                el = el.border_color(p.danger.to_hsla());
            }
            div()
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                .child(el)
                .when_some(err, |d, msg| d.child(ui::error_text(msg.clone(), p)))
                .into_any_element()
        };
        let common = vec![
            ui::field("Name", text_field(&i.name, &p), &p).into_any_element(),
            ui::field(
                "Method",
                method_input(&i.method, &i.method_list, &p).with_size(Size::Medium),
                &p,
            )
            .into_any_element(),
            ui::field("URL pattern", text_field(&i.pattern, &p), &p).into_any_element(),
        ];
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .pt(px(space::MD))
            .child(ui::divider(&p));
        match list {
            RuleList::MapLocal => {
                let rule = config.map_local_rules.iter().find(|r| r.id == id).cloned();
                let mut fields = common;
                fields.push(
                    ui::field(
                        "Status code",
                        validated_input(&i.status, self.validation.status.as_ref(), &p),
                        &p,
                    )
                    .into_any_element(),
                );
                let file_name = rule.as_ref().and_then(|r| r.file_name.clone());
                let size = rule
                    .as_ref()
                    .map(|r| r.body_base64.len() * 3 / 4)
                    .unwrap_or(0);
                let file_summary = match file_name {
                    Some(name) => format!("{name} · {}", ui::format_bytes(size)),
                    None if size > 0 => format!("Inline body · {}", ui::format_bytes(size)),
                    None => "No file chosen".to_string(),
                };
                col = col
                    .child(ui::grid(fields))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(space::MD))
                            .child(
                                Button::new("map-local-file")
                                    .label("Choose response file")
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
                            )
                            .child(ui::muted(file_summary, &p)),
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
                fields.push(ui::field("Group", text_field(&i.group, &p), &p).into_any_element());
                fields.push(ui::field("Host", text_field(&i.host, &p), &p).into_any_element());
                fields.push(
                    ui::field(
                        "Port",
                        validated_input(&i.port, self.validation.port.as_ref(), &p),
                        &p,
                    )
                    .into_any_element(),
                );
                fields.push(
                    ui::field("Path from", text_field(&i.path_from, &p), &p).into_any_element(),
                );
                fields
                    .push(ui::field("Path to", text_field(&i.path_to, &p), &p).into_any_element());
                let scheme_buttons =
                    ["http", "https"]
                        .into_iter()
                        .fold(div().flex().gap(px(space::XS)), |d, s| {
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
                                            this.notice.clear();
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
                let is_remove = op == "remove";
                let mut fields = common;
                fields.push(ui::field("Group", text_field(&i.group, &p), &p).into_any_element());
                fields.push(
                    ui::field(
                        "Status code",
                        validated_input(&i.status, self.validation.status.as_ref(), &p),
                        &p,
                    )
                    .into_any_element(),
                );
                fields.push(
                    ui::field("Header", text_field(&i.header_name, &p), &p).into_any_element(),
                );
                fields.push(
                    ui::field(
                        "Header value",
                        Input::new(&i.header_value).disabled(is_remove),
                        &p,
                    )
                    .into_any_element(),
                );
                fields.push(
                    ui::field("Find in body", text_field(&i.find, &p), &p).into_any_element(),
                );
                fields.push(
                    ui::field("Replace with", text_field(&i.replace, &p), &p).into_any_element(),
                );
                let rid = id.to_string();
                let phase_buttons = [("request", "Request"), ("response", "Response")]
                    .into_iter()
                    .fold(div().flex().gap(px(space::XS)), |d, (key, label)| {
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
                                        this.notice.clear();
                                    }
                                    cx.notify();
                                })),
                        )
                    });
                let action_buttons = [("set", "Set"), ("remove", "Remove")].into_iter().fold(
                    div().flex().gap(px(space::XS)),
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
                                        this.notice.clear();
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
                            .flex_wrap()
                            .gap(px(space::XL))
                            .child(ui::field("Apply to", phase_buttons, &p))
                            .child(ui::field("Header action", action_buttons, &p)),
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
                fields.push(ui::field("Group", text_field(&i.group, &p), &p).into_any_element());
                let action_buttons = [("respond", "Respond"), ("close", "Close connection")]
                    .into_iter()
                    .fold(div().flex().gap(px(space::XS)), |d, (key, label)| {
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
                                        if key == "close" {
                                            this.validation.status = None;
                                        }
                                        this.notice.clear();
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
                        .child(div().w(px(180.0)).child(ui::field(
                            "Status code",
                            validated_input(&i.status, self.validation.status.as_ref(), &p),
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
        fade_in(
            col,
            SharedString::from(format!("rule-editor-{id}")),
            motion::FAST_MS,
        )
        .into_any_element()
    }

    fn render_network(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(network) = self.config.as_ref().map(|c| c.network.clone()) else {
            return ui::muted("Connecting to Streamglass", &p).into_any_element();
        };
        if !self.network_inputs_loaded {
            self.load_network_inputs(window, cx);
        }
        let saved_network = self
            .baseline
            .as_ref()
            .map(|c| c.network.clone())
            .unwrap_or_else(|| network.clone());
        let network_dirty = saved_network != network;
        let saved_preset = matching_preset(&saved_network);
        let saved_label = saved_preset
            .and_then(|k| PRESETS.iter().find(|p| p.0 == k))
            .map(|p| p.1)
            .unwrap_or("Custom");
        let current = matching_preset(&network);
        let status = div()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .child(
                div()
                    .flex_none()
                    .w(px(space::MD))
                    .h(px(space::MD))
                    .rounded_full()
                    .bg(if saved_network.enabled {
                        p.q_ok.to_hsla()
                    } else {
                        p.muted.to_hsla()
                    }),
            )
            .child(ui::strong(if saved_network.enabled {
                "Active"
            } else {
                "Inactive"
            }))
            .child(
                ui::muted(
                    if saved_network.enabled {
                        format!(
                            "Throttling {} · {saved_label}",
                            if saved_network.host_pattern.trim().is_empty()
                                || saved_network.host_pattern == "*"
                            {
                                "all hosts"
                            } else {
                                saved_network.host_pattern.as_str()
                            }
                        )
                    } else {
                        "Off · bypassed while capture is paused".to_string()
                    },
                    &p,
                )
                .flex_1()
                .min_w(px(0.0))
                .truncate(),
            )
            .when(network_dirty, |d| {
                d.child(ui::pill("Changes after Save", p.q_warn, &p))
            })
            .child(
                Switch::new("network-enabled")
                    .checked(network.enabled)
                    .accessibility_label("Enable network profile")
                    .tooltip(if network.enabled {
                        "Disable network conditioning"
                    } else {
                        "Enable network conditioning"
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        if let Some(c) = this.config.as_mut() {
                            c.network.enabled = *checked;
                            this.notice.clear();
                        }
                        cx.notify();
                    })),
            );
        let pill_chip = |id: SharedString,
                         label: &'static str,
                         tooltip: String,
                         pressed: bool,
                         p: &StreamglassPalette| {
            focusable_button(
                div()
                    .id(id)
                    .aria_toggled(if pressed {
                        Toggled::True
                    } else {
                        Toggled::False
                    })
                    .flex_none()
                    .px(px(space::LG))
                    .py(px(space::XS))
                    .rounded(px(radii::PILL))
                    .border_1()
                    .border_color(if pressed {
                        p.selection_border.to_hsla()
                    } else {
                        p.control_border.to_hsla()
                    })
                    .text_size(px(typography::H3))
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .tooltip_text(tooltip)
                    .when(pressed, |d| {
                        d.bg(p.selection.to_hsla())
                            .text_color(p.selection_text.to_hsla())
                    })
                    .when(!pressed, |d| d.hover(|s| s.bg(p.hover.to_hsla())))
                    .child(label),
                p,
            )
        };
        let mut chips = div().flex().flex_wrap().gap(px(space::SM));
        for (key, label, delay, down, up) in PRESETS {
            let tip = if key == "none" {
                "No latency or bandwidth cap".to_string()
            } else {
                format!("{delay} ms delay · ↓ {down} / ↑ {up} Kbps")
            };
            chips = chips.child(
                pill_chip(
                    SharedString::from(format!("preset-{key}")),
                    label,
                    tip,
                    current == Some(key),
                    &p,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(c) = this.config.as_mut() {
                        apply_preset(&mut c.network, key);
                        this.notice.clear();
                    }
                    this.validation.delay = None;
                    this.validation.download = None;
                    this.validation.upload = None;
                    this.load_network_inputs(window, cx);
                    cx.notify();
                })),
            );
        }
        if current.is_none() {
            chips = chips.child(
                div()
                    .flex_none()
                    .px(px(space::LG))
                    .py(px(space::XS))
                    .rounded(px(radii::PILL))
                    .border_1()
                    .border_dashed()
                    .border_color(p.selection_border.to_hsla())
                    .bg(p.selection.to_hsla())
                    .text_color(p.selection_text.to_hsla())
                    .text_size(px(typography::H3))
                    .child("Custom"),
            );
        }
        let validated_input = |input: &Entity<InputState>,
                               err: Option<&String>,
                               p: &StreamglassPalette|
         -> AnyElement {
            let mut el = text_field(input, &p);
            if err.is_some() {
                el = el.border_color(p.danger.to_hsla());
            }
            div()
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                .child(el)
                .when_some(err, |d, msg| d.child(ui::error_text(msg.clone(), p)))
                .into_any_element()
        };
        let i = &self.inputs;
        ui::card(&p)
            .p(px(space::LG))
            .gap(px(space::LG))
            .child(ui::h3("Network profile", &p))
            .child(status)
            .child(ui::field("Presets", chips, &p))
            .child(ui::divider(&p))
            .child(
                div()
                    .flex()
                    .gap(px(space::LG))
                    .child(div().flex_1().min_w(px(0.0)).child(ui::field(
                        "Delay (ms)",
                        validated_input(&i.delay, self.validation.delay.as_ref(), &p),
                        &p,
                    )))
                    .child(div().flex_1().min_w(px(0.0)).child(ui::field(
                        "Download (Kbps)",
                        validated_input(&i.download, self.validation.download.as_ref(), &p),
                        &p,
                    )))
                    .child(div().flex_1().min_w(px(0.0)).child(ui::field(
                        "Upload (Kbps)",
                        validated_input(&i.upload, self.validation.upload.as_ref(), &p),
                        &p,
                    ))),
            )
            .child(ui::grid(vec![
                ui::field("Host pattern", text_field(&i.host_pattern, &p), &p).into_any_element(),
                ui::field("Device ID", text_field(&i.device, &p), &p).into_any_element(),
            ]))
            .into_any_element()
    }

    /// Optional pinned footer controls for `ToolsWindow` (outside the scrolling body).
    pub fn render_footer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = ui::palette(cx);
        let section_dirty = self.is_tool_dirty(self.tool);
        let any_dirty = self.is_dirty();
        let has_errors = self.validation.has_any();
        let save_disabled = self.busy || !any_dirty || has_errors;
        let save_tooltip = if has_errors {
            "Fix invalid values before saving"
        } else if !any_dirty {
            "No unsaved changes"
        } else {
            "Save traffic settings"
        };
        Some(
            div()
                .flex()
                .flex_1()
                .min_w(px(0.0))
                .items_center()
                .gap(px(space::MD))
                .child(
                    Button::new("traffic-save")
                        .primary()
                        .px(px(space::LG))
                        .label(if self.busy { "Saving" } else { "Save" })
                        .tooltip(save_tooltip)
                        .disabled(save_disabled)
                        .when(!save_disabled, |b| b.cursor_pointer())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.save(cx);
                        })),
                )
                .when(section_dirty, |d| {
                    d.child(
                        Button::new("traffic-revert")
                            .px(px(space::LG))
                            .label("Revert")
                            .tooltip("Discard unsaved changes in this tool")
                            .disabled(self.busy)
                            .when(!self.busy, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.revert_current_section(cx);
                            })),
                    )
                    .child(ui::pill("Unsaved changes", p.q_warn, &p))
                })
                .when(!section_dirty && any_dirty, |d| {
                    d.child(ui::muted("Unsaved changes in other traffic tools", &p))
                })
                .when(!any_dirty && !self.notice.is_empty(), |d| {
                    d.child(ui::muted(self.notice.clone(), &p))
                })
                .into_any_element(),
        )
    }
}

impl Render for TrafficToolsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let nav = if window.viewport_size().width <= px(760.0) {
            metrics::TOOLS_NAV_WIDTH_COMPACT
        } else {
            metrics::TOOLS_NAV_WIDTH
        };
        let compact = zoom::logical(window.viewport_size().width) - nav - 28.0 <= 560.0;
        let body = match RuleList::for_tool(self.tool) {
            Some(list) => self.render_rule_list(list, compact, window, cx),
            None => self.render_network(window, cx),
        };
        let inline_footer = if self.external_footer {
            None
        } else {
            self.render_footer(cx)
        };
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .when(!self.error.is_empty(), |d| {
                d.child(
                    div()
                        .rounded(px(radii::CALLOUT))
                        .overflow_hidden()
                        .border_1()
                        .border_color(p.banner_border(BannerTone::Error).to_hsla())
                        .child(ui::banner(
                            BannerTone::Error,
                            self.error.clone(),
                            vec![
                                Button::new("traffic-err-dismiss")
                                    .icon(IconName::X)
                                    .small()
                                    .ghost()
                                    .tooltip("Dismiss")
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.error.clear();
                                        cx.notify();
                                    }))
                                    .into_any_element(),
                            ],
                            &p,
                        )),
                )
            })
            .child(body)
            .when_some(inline_footer, |d, footer| {
                d.child(
                    div()
                        .pt(px(space::MD))
                        .border_t_1()
                        .border_color(p.line_subtle.to_hsla())
                        .flex()
                        .child(footer),
                )
            })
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

    #[test]
    fn validation_matches_engine_limits() {
        assert_eq!(validate_status_code("200", 200, 599, false), Ok(Some(200)));
        assert!(validate_status_code("199", 200, 599, false).is_err());
        assert!(validate_status_code("", 200, 599, false).is_err());
        assert_eq!(validate_status_code("", 200, 599, true), Ok(None));
        assert!(validate_status_code("302", 400, 599, false).is_err());
        assert_eq!(validate_status_code("403", 400, 599, false), Ok(Some(403)));
        assert_eq!(validate_optional_port(""), Ok(None));
        assert_eq!(validate_optional_port("8080"), Ok(Some(8080)));
        assert!(validate_optional_port("0").is_err());
        assert!(validate_optional_port("70000").is_err());
        assert_eq!(validate_u64_range("60000", 0, 60_000), Ok(60_000));
        assert!(validate_u64_range("60001", 0, 60_000).is_err());
    }

    #[test]
    fn section_dirty_and_revert_are_isolated() {
        let mut baseline = TrafficRulesConfig::default();
        add_rule(&mut baseline, RuleList::Block);
        let mut draft = baseline.clone();
        add_rule(&mut draft, RuleList::Rewrite);
        draft.network.enabled = true;

        assert!(!tool_section_dirty(&draft, &baseline, ToolId::Block));
        assert!(tool_section_dirty(&draft, &baseline, ToolId::Rewrite));
        assert!(tool_section_dirty(
            &draft,
            &baseline,
            ToolId::NetworkConditioner
        ));

        revert_tool_section(&mut draft, &baseline, ToolId::Rewrite);
        assert!(!tool_section_dirty(&draft, &baseline, ToolId::Rewrite));
        assert!(tool_section_dirty(
            &draft,
            &baseline,
            ToolId::NetworkConditioner
        ));
    }
}
