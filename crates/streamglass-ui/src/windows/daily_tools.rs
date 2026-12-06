//! Tools ▸ Daily work (`DailyTools.tsx`, `daily-tools.mjs`, `custom-fields.mjs`, spec §3.E):
//! Sessions, Journeys, Custom Fields, Assertions, Repeat, Saved filters and Notes.
//!
//! Productivity configuration (journey keys, custom fields, assertions, saved filters) is a
//! draft of [`ProductivityConfig`] saved with `save_productivity(config, expected_revision)`;
//! the engine validates JSONPath, the 16384-character field-script limit and stale revisions.
//! Sessions, repeat jobs and notes act on the engine directly.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{
    Editor, EditorState, Input, InputEvent, InputState, Textarea, TextareaState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, PromptLevel,
    Render, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, div,
};
use std::collections::HashMap;

use serde_json::{Value, json};
use streamglass_core::{
    AssertionConfig, CaptureAnnotation, CaptureSessionMeta, CustomFieldConfig, FieldLocation,
    ProductivityConfig, SavedFilter, SearchCondition,
};

use super::compare_diff::path_segments;
use super::tools_window::tool_empty;
use super::ui;
use crate::bridge::ToolId;
use crate::components::TooltipText as _;
use crate::components::editor_support;
use crate::components::motion::fade_slide_down;
use crate::state::{
    ContentType, Joiner, Library, MatchMode, Protocol, SearchScope, TrafficFilters,
};
use crate::theme::{RowHighlight, StreamglassPalette, motion, radii, space, typography};

/// `FIELD_SCRIPT_LIMIT` (`custom-fields.mjs:22`).
pub const FIELD_SCRIPT_LIMIT: usize = 16384;
/// `FIELD_SCRIPT_TEMPLATE`.
pub const FIELD_SCRIPT_TEMPLATE: &str =
    "function onCustomField(values, context) {\n  return values;\n}\n";
/// Custom-field location sources.
pub const FIELD_SOURCES: [(&str, &str); 5] = [
    ("response", "Response body"),
    ("request", "Request body"),
    ("event", "SSE event"),
    ("requestHeader", "Request header"),
    ("responseHeader", "Response header"),
];
/// Assertion kinds (`DailyTools.tsx`).
pub const ASSERTION_KINDS: [(&str, &str); 4] = [
    ("required-field", "Required JSON field"),
    ("first-data", "First SSE event in time"),
    ("terminal-event", "Terminal SSE event"),
    ("duplicate-event-id", "Repeated SSE event IDs"),
];
/// Note highlight colors.
pub const NOTE_COLORS: [&str; 6] = ["", "blue", "green", "amber", "red", "purple"];

/// Events the Tools window reacts to.
#[derive(Debug, Clone)]
pub enum DailyEvent {
    /// Compare an archived session record with live traffic (opens Compare).
    CompareArchived { label: String, record: Value },
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Evaluate a simple JSONPath (`$.a.b[0]`, `[*]`, `.*`, quoted keys) against a value.
pub fn json_path_values(value: &Value, path: &str) -> Vec<Value> {
    let mut nodes = vec![value.clone()];
    for segment in path_segments(path) {
        let mut next = Vec::new();
        for node in nodes {
            match (&node, segment.as_str()) {
                (Value::Object(map), "*") => next.extend(map.values().cloned()),
                (Value::Array(items), "*") => next.extend(items.iter().cloned()),
                (Value::Object(map), key) => next.extend(map.get(key).cloned()),
                (Value::Array(items), index) => next.extend(
                    index
                        .parse::<usize>()
                        .ok()
                        .and_then(|i| items.get(i).cloned()),
                ),
                _ => {}
            }
        }
        nodes = next;
    }
    nodes
}

/// Preview the values one location extracts from a serialized capture.
pub fn preview_location(record: &Value, location: &FieldLocation) -> Vec<String> {
    let render = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let body_values = |text: Option<&str>| -> Vec<String> {
        text.and_then(|t| serde_json::from_str::<Value>(t).ok())
            .map(|v| {
                json_path_values(&v, &location.path)
                    .iter()
                    .map(render)
                    .collect()
            })
            .unwrap_or_default()
    };
    let headers = |message: &str| -> Vec<String> {
        record
            .get(message)
            .and_then(|m| m.get("headers"))
            .and_then(Value::as_array)
            .map(|pairs| {
                pairs
                    .iter()
                    .filter_map(|p| p.as_array())
                    .filter(|p| {
                        p.first()
                            .and_then(Value::as_str)
                            .is_some_and(|n| n.eq_ignore_ascii_case(location.path.trim()))
                    })
                    .filter_map(|p| p.get(1).and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    match location.source.as_str() {
        "request" => body_values(
            record
                .get("request")
                .and_then(|m| m.get("body"))
                .and_then(Value::as_str),
        ),
        "response" => body_values(
            record
                .get("response")
                .and_then(|m| m.get("body"))
                .and_then(Value::as_str),
        ),
        "event" => record
            .get("events")
            .and_then(Value::as_array)
            .map(|events| {
                events
                    .iter()
                    .flat_map(|e| body_values(e.get("data").and_then(Value::as_str)))
                    .collect()
            })
            .unwrap_or_default(),
        "requestHeader" => headers("request"),
        "responseHeader" => headers("response"),
        _ => Vec::new(),
    }
}

/// A script over the limit disables Done (`custom-fields.css`).
pub fn script_within_limit(script: &str) -> bool {
    script.chars().count() <= FIELD_SCRIPT_LIMIT
}

/// Card subtitle: "Script · " prefix when a field has a transform.
pub fn field_summary(field: &CustomFieldConfig) -> String {
    let locations: Vec<String> = field
        .locations
        .iter()
        .map(|l| format!("{} {}", l.source, l.path))
        .collect();
    let prefix = if field
        .script
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        "Script · "
    } else {
        ""
    };
    format!("{prefix}{}", locations.join(", "))
}

/// Move an item (drag reorder / Move up-down) within a vector.
pub fn move_item<T>(items: &mut Vec<T>, from: usize, to: usize) -> bool {
    if from >= items.len() || to >= items.len() || from == to {
        return false;
    }
    let item = items.remove(from);
    items.insert(to, item);
    true
}

/// Flatten a JSON document into `(JSONPath, sample)` leaves for the "Pick from capture" list
/// (arrays contribute their first element as `[*]`, depth and count are capped).
pub fn flatten_json_paths(value: &Value, limit: usize) -> Vec<(String, String)> {
    fn walk(v: &Value, path: &str, depth: usize, out: &mut Vec<(String, String)>, limit: usize) {
        if out.len() >= limit || depth > 6 {
            return;
        }
        match v {
            Value::Object(map) => {
                for (key, child) in map {
                    let plain =
                        !key.is_empty() && key.chars().all(|c| c.is_alphanumeric() || c == '_');
                    let next = if plain {
                        format!("{path}.{key}")
                    } else {
                        format!("{path}['{key}']")
                    };
                    walk(child, &next, depth + 1, out, limit);
                }
            }
            Value::Array(items) => {
                if let Some(first) = items.first() {
                    walk(first, &format!("{path}[*]"), depth + 1, out, limit);
                }
            }
            Value::Null => {}
            Value::String(text) => out.push((path.to_string(), text.chars().take(40).collect())),
            other => out.push((path.to_string(), other.to_string())),
        }
    }
    let mut out = Vec::new();
    walk(value, "$", 0, &mut out, limit);
    out
}

/// A correlation-key candidate found in recent captures (`detectCorrelationKeys`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySuggestion {
    /// `"path"` (JSONPath) or `"header"`.
    pub kind: &'static str,
    pub key: String,
    pub count: usize,
    pub sample: String,
}

const KEY_HINTS: [&str; 10] = [
    "search",
    "request",
    "trace",
    "correlation",
    "session",
    "booking",
    "journey",
    "flow",
    "transaction",
    "order",
];
const HEADER_HINTS: [&str; 5] = [
    "request-id",
    "trace",
    "correlation",
    "session",
    "transaction",
];

fn is_key_candidate(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with("id") && KEY_HINTS.iter().any(|hint| lower.contains(hint))
}

/// Suggest IDs shared by recent captures: `searchId`-like JSON fields and `x-request-id`-like
/// headers, most frequent first.
pub fn detect_correlation_keys(records: &[Value]) -> Vec<KeySuggestion> {
    let mut found: Vec<KeySuggestion> = Vec::new();
    let mut bump = |kind: &'static str, key: String, sample: String| {
        if let Some(item) = found.iter_mut().find(|i| i.kind == kind && i.key == key) {
            item.count += 1;
        } else {
            found.push(KeySuggestion {
                kind,
                key,
                count: 1,
                sample,
            });
        }
    };
    for record in records {
        let mut seen: Vec<(&'static str, String)> = Vec::new();
        let mut docs: Vec<Value> = Vec::new();
        for message in ["request", "response"] {
            if let Some(doc) = record
                .get(message)
                .and_then(|m| m.get("body"))
                .and_then(Value::as_str)
                .and_then(|b| serde_json::from_str::<Value>(b).ok())
            {
                docs.push(doc);
            }
            if let Some(pairs) = record
                .get(message)
                .and_then(|m| m.get("headers"))
                .and_then(Value::as_array)
            {
                for pair in pairs.iter().filter_map(Value::as_array) {
                    let name = pair
                        .first()
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_lowercase();
                    if HEADER_HINTS.iter().any(|h| name.contains(h))
                        && !seen.iter().any(|(k, n)| *k == "header" && *n == name)
                    {
                        seen.push(("header", name.clone()));
                        bump(
                            "header",
                            name,
                            pair.get(1)
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .chars()
                                .take(40)
                                .collect(),
                        );
                    }
                }
            }
        }
        for event in record
            .get("events")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(doc) = event
                .get("data")
                .and_then(Value::as_str)
                .and_then(|b| serde_json::from_str::<Value>(b).ok())
            {
                docs.push(doc);
            }
        }
        for doc in &docs {
            for (path, sample) in flatten_json_paths(doc, 200) {
                let last = path
                    .rsplit('.')
                    .next()
                    .unwrap_or("")
                    .trim_end_matches("[*]");
                if is_key_candidate(last) && !seen.iter().any(|(k, n)| *k == "path" && *n == path) {
                    seen.push(("path", path.clone()));
                    bump("path", path, sample);
                }
            }
        }
    }
    found.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));
    found.truncate(8);
    found
}

/// Plain-language summary of the active table filters (`Saved filters` current view).
pub fn describe_filters(filters: &TrafficFilters) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !filters.search.text.trim().is_empty() {
        parts.push(format!("“{}”", filters.search.text.trim()));
    }
    parts.extend(
        filters
            .quick
            .protocols
            .iter()
            .map(|p| p.label().to_string()),
    );
    parts.extend(filters.quick.statuses.iter().map(|s| format!("{s}xx")));
    parts.extend(
        filters
            .quick
            .content_types
            .iter()
            .map(|t| t.as_str().to_string()),
    );
    if let Some(device) = filters
        .device
        .as_deref()
        .filter(|d| !d.is_empty() && *d != "all")
    {
        parts.push(device.to_string());
    }
    if let Some(app) = filters.application.as_deref().filter(|a| !a.is_empty()) {
        parts.push(app.to_string());
    }
    match filters.library {
        Library::Sse => parts.push("SSE only".into()),
        Library::Pinned => parts.push("pinned".into()),
        Library::Saved => parts.push("saved".into()),
        Library::All => {}
    }
    if parts.is_empty() {
        "any content".into()
    } else {
        parts.join(" · ")
    }
}

/// The path of a URL without scheme and host (waterfall rows).
fn short_path(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    match rest.find('/') {
        Some(i) => rest[i..].to_string(),
        None => "/".to_string(),
    }
}

/// How many recent captures the journey and key-detection passes read.
const JOURNEY_SCAN_LIMIT: usize = 120;
const DETECT_SCAN_LIMIT: usize = 15;

/// One request inside a journey timeline / the uncorrelated list.
#[derive(Debug, Clone, PartialEq)]
pub struct JourneyRow {
    pub id: String,
    pub method: String,
    pub url: String,
    pub started_at: f64,
    pub duration_ms: Option<f64>,
}

/// A correlated group of requests with its waterfall span.
#[derive(Debug, Clone, PartialEq)]
pub struct JourneyView {
    pub correlation_id: String,
    pub rows: Vec<JourneyRow>,
    pub started_at: f64,
    pub span_ms: f64,
}

/// Where a picked JSONPath goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickTarget {
    Location(usize),
    Assertion,
}

/// Small disclosure header (`<details><summary>`).
pub(super) fn disclosure(
    id: &'static str,
    open: bool,
    label: impl Into<SharedString>,
    p: &StreamglassPalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let text_hover = p.text.to_hsla();
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(space::SM))
        .py(px(space::XXS))
        .cursor_pointer()
        .text_size(px(typography::TOOLBAR_LABEL))
        .text_color(p.text_secondary.to_hsla())
        .hover(move |s| s.text_color(text_hover))
        .child(ui::icon(
            if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            },
            13.0,
            p.muted,
        ))
        .child(label.into())
}

fn describe_saved_view(view: &SavedFilter) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !view.filter.trim().is_empty() {
        parts.push(format!("“{}”", view.filter.trim()));
    }
    parts.extend(view.protocols.iter().cloned());
    parts.extend(view.statuses.iter().map(|s| format!("{s}xx")));
    if let Some(types) = &view.content_types {
        parts.extend(types.iter().cloned());
    }
    if !view.device.is_empty() && view.device != "all" {
        parts.push(view.device.clone());
    }
    if let Some(app) = view.application.as_deref().filter(|a| !a.is_empty()) {
        parts.push(app.to_string());
    }
    match view.library.as_str() {
        "sse" => parts.push("SSE only".into()),
        "pinned" => parts.push("pinned".into()),
        "saved" => parts.push("saved".into()),
        _ => {}
    }
    if parts.is_empty() {
        "All traffic".into()
    } else {
        parts.join(" · ")
    }
}

fn assertion_subtitle(a: &AssertionConfig, kind_label: &str) -> String {
    let mut parts = vec![
        kind_label.to_string(),
        format!("{} {}", a.method, a.pattern),
    ];
    match a.kind.as_str() {
        "required-field" => {
            if !a.path.trim().is_empty() {
                parts.push(format!("{} {}", a.source, a.path.trim()));
            }
        }
        "first-data" => {
            if !a.event_name.trim().is_empty() {
                parts.push(format!("event {}", a.event_name.trim()));
            }
            parts.push(format!("≤ {} ms", a.timeout_ms));
        }
        "terminal-event" if !a.event_name.trim().is_empty() => {
            parts.push(format!("event {}", a.event_name.trim()));
        }
        _ => {}
    }
    parts.join(" · ")
}

fn color_label(color: &str) -> &'static str {
    match color {
        "blue" => "Blue highlight",
        "green" => "Green highlight",
        "amber" => "Amber highlight",
        "red" => "Red highlight",
        "purple" => "Purple highlight",
        _ => "No highlight",
    }
}

fn library_api(library: Library) -> &'static str {
    match library {
        Library::All => "all",
        Library::Sse => "sse",
        Library::Pinned => "pinned",
        Library::Saved => "saved",
    }
}

/// The current table filters as a saved view (`currentToolsView`).
pub fn view_from_filters(id: String, name: String, filters: &TrafficFilters) -> SavedFilter {
    let search = &filters.search;
    SavedFilter {
        id,
        name,
        filter: search.text.clone(),
        scope: search.scope.as_api().into(),
        mode: search.mode.as_api().into(),
        protocols: filters
            .quick
            .protocols
            .iter()
            .map(|p| p.label().to_string())
            .collect(),
        statuses: filters.quick.statuses.clone(),
        device: filters.device.clone().unwrap_or_else(|| "all".into()),
        application: filters.application.clone(),
        library: library_api(filters.library).into(),
        conditions: Some(
            search
                .conditions
                .iter()
                .map(|c| SearchCondition {
                    joiner: c.joiner.as_api().into(),
                    scope: c.scope.as_api().into(),
                    mode: c.mode.as_api().into(),
                    filter: c.text.clone(),
                })
                .collect(),
        ),
        content_types: Some(
            filters
                .quick
                .content_types
                .iter()
                .map(|t| t.as_str().to_string())
                .collect(),
        ),
    }
}

/// `applySavedView` (domain and the TLS-errors pill are left alone).
pub fn apply_view(filters: &mut TrafficFilters, view: &SavedFilter) {
    filters.applied_view_id = Some(view.id.clone());
    let s = &mut filters.search;
    s.text = view.filter.clone();
    s.scope = SearchScope::ALL
        .into_iter()
        .find(|x| x.as_api() == view.scope)
        .unwrap_or_default();
    s.mode = MatchMode::ALL
        .into_iter()
        .find(|x| x.as_api() == view.mode)
        .unwrap_or_default();
    s.conditions = view
        .conditions
        .iter()
        .flatten()
        .take(crate::state::MAX_EXTRA_CONDITIONS)
        .map(|c| crate::state::ExtraCondition {
            joiner: if c.joiner.eq_ignore_ascii_case("or") {
                Joiner::Or
            } else {
                Joiner::And
            },
            scope: SearchScope::ALL
                .into_iter()
                .find(|x| x.as_api() == c.scope)
                .unwrap_or_default(),
            mode: MatchMode::ALL
                .into_iter()
                .find(|x| x.as_api() == c.mode)
                .unwrap_or_default(),
            text: c.filter.clone(),
        })
        .collect();
    s.matching_ids = None;
    s.open = !s.text.is_empty() || !s.conditions.is_empty();
    filters.quick.protocols = view
        .protocols
        .iter()
        .filter_map(|p| {
            Protocol::ALL
                .into_iter()
                .find(|x| x.label().eq_ignore_ascii_case(p))
        })
        .collect();
    filters.quick.statuses = view
        .statuses
        .iter()
        .copied()
        .filter(|s| (1..=5).contains(s))
        .collect();
    filters.quick.content_types = view
        .content_types
        .iter()
        .flatten()
        .filter_map(|t| ContentType::parse(t))
        .collect();
    filters.device = Some(view.device.clone()).filter(|d| !d.is_empty() && d != "all");
    filters.application = view.application.clone().filter(|a| !a.is_empty());
    filters.library = match view.library.as_str() {
        "sse" => Library::Sse,
        "pinned" => Library::Pinned,
        "saved" => Library::Saved,
        _ => Library::All,
    };
}

/// Repeat job request body (`/api/replay-jobs` POST).
pub fn repeat_config(
    record: &Value,
    count: u32,
    interval_ms: u32,
    timeout_ms: u32,
    stop_on_error: bool,
) -> Value {
    let request = record.get("request").cloned().unwrap_or(Value::Null);
    json!({
        "request": {
            "url": request.get("url").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| record.get("url").cloned().unwrap_or_default()),
            "method": request.get("method").cloned().filter(|v| !v.is_null()).unwrap_or_else(|| record.get("method").cloned().unwrap_or_default()),
            "headers": request.get("headers").cloned().unwrap_or_else(|| json!([])),
            "bodyBase64": request.get("bodyBase64").cloned().unwrap_or_else(|| json!("")),
        },
        "count": count,
        "intervalMs": interval_ms,
        "timeoutMs": timeout_ms,
        "stopOnError": stop_on_error,
        "confirmSend": true,
    })
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

struct LocationRow {
    source: String,
    path: Entity<InputState>,
    pattern: Entity<InputState>,
    method: Entity<InputState>,
}

pub struct DailyToolsPanel {
    tool: ToolId,
    config: Option<ProductivityConfig>,
    baseline: Option<ProductivityConfig>,
    revision: u64,
    busy: bool,
    error: String,
    notice: String,
    // sessions
    sessions: Vec<CaptureSessionMeta>,
    session_name: Entity<InputState>,
    browsing: Option<(String, String, Vec<Value>)>,
    // journeys
    journey_paths: Entity<EditorState>,
    journey_headers: Entity<EditorState>,
    journey_inventory: Entity<InputState>,
    journey_hydrated: bool,
    journey_value: Entity<InputState>,
    journeys: Vec<JourneyView>,
    uncorrelated: Vec<JourneyRow>,
    updated_at: String,
    settings_open: bool,
    uncorrelated_open: bool,
    suggestions: Option<Vec<KeySuggestion>>,
    suggestion_source: String,
    // shared capture picker (Custom Fields preview, Repeat, Notes, path picking)
    pick_query: Entity<InputState>,
    pick_errors: bool,
    preview_id: Option<String>,
    repeat_id: Option<String>,
    note_id: Option<String>,
    note_hydrated_id: Option<String>,
    path_picker: Option<PickTarget>,
    // fields
    open_field: Option<String>,
    confirm_delete_field: Option<String>,
    field_name: Entity<InputState>,
    field_locations: Vec<LocationRow>,
    field_script: Entity<EditorState>,
    field_script_on: bool,
    // assertions
    open_assertion: Option<String>,
    confirm_delete_assertion: Option<String>,
    a_name: Entity<InputState>,
    a_pattern: Entity<InputState>,
    a_method: Entity<InputState>,
    a_path: Entity<InputState>,
    a_event: Entity<InputState>,
    a_timeout: Entity<InputState>,
    // repeat
    repeat_count: Entity<InputState>,
    repeat_interval: Entity<InputState>,
    repeat_timeout: Entity<InputState>,
    stop_on_error: bool,
    jobs: Vec<Value>,
    // saved filters
    view_name: Entity<InputState>,
    renaming: Option<String>,
    rename: Entity<InputState>,
    // notes
    notes_query: Entity<InputState>,
    note_text: Entity<TextareaState>,
    capture_picker_scroll: ScrollHandle,
    path_picker_scroll: ScrollHandle,
    parent_scroll: Option<ScrollHandle>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DailyEvent> for DailyToolsPanel {}

impl DailyToolsPanel {
    pub fn new(tool: ToolId, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let notes_query = ui::input(window, cx, "Search notes", "");
        let rerender = cx.subscribe(&notes_query, |_: &mut Self, _, _: &InputEvent, cx| {
            cx.notify()
        });
        let pick_query = ui::input(window, cx, "Search captures", "");
        let pick_sub = cx.subscribe(&pick_query, |_: &mut Self, _, _: &InputEvent, cx| {
            cx.notify()
        });
        let session_name = ui::input(window, cx, "Session name", "");
        let session_sub = cx.subscribe(&session_name, |_: &mut Self, _, _: &InputEvent, cx| {
            cx.notify()
        });
        let journey_value = ui::input(window, cx, "Journey ID", "");
        let journey_val_sub = cx.subscribe(
            &journey_value,
            |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_journey_filter(cx);
                } else {
                    cx.notify();
                }
            },
        );
        let repeat_count = ui::input(window, cx, "5", "5");
        let repeat_count_sub = cx
            .subscribe(&repeat_count, |_: &mut Self, _, _: &InputEvent, cx| {
                cx.notify()
            });
        let view_name = ui::input(window, cx, "Filter name", "");
        let view_name_sub = cx.subscribe_in(
            &view_name,
            window,
            |this: &mut Self, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save_current_view(window, cx);
                } else {
                    cx.notify();
                }
            },
        );
        let store_sub = cx.observe(&crate::store(cx), |_: &mut Self, _, cx| cx.notify());
        let mut this = Self {
            tool,
            config: None,
            baseline: None,
            revision: 0,
            busy: false,
            error: String::new(),
            notice: String::new(),
            sessions: Vec::new(),
            session_name,
            browsing: None,
            journey_paths: cx.new(|cx| {
                EditorState::new(window, cx)
                    .line_number(true)
                    .searchable(true)
                    .replaceable(true)
                    .soft_wrap(true)
                    .scroll_bounce(false)
                    .scroll_beyond_last_line(Some(0))
                    .context_menu(true)
                    .placeholder("$.context.searchId")
            }),
            journey_headers: cx.new(|cx| {
                EditorState::new(window, cx)
                    .line_number(true)
                    .searchable(true)
                    .replaceable(true)
                    .soft_wrap(true)
                    .scroll_bounce(false)
                    .scroll_beyond_last_line(Some(0))
                    .context_menu(true)
                    .placeholder("x-request-id")
            }),
            journey_inventory: ui::input(window, cx, "Inventory path (optional)", ""),
            journey_hydrated: false,
            journey_value,
            journeys: Vec::new(),
            uncorrelated: Vec::new(),
            updated_at: String::new(),
            settings_open: false,
            uncorrelated_open: false,
            suggestions: None,
            suggestion_source: String::new(),
            pick_query,
            pick_errors: false,
            preview_id: None,
            repeat_id: None,
            note_id: None,
            note_hydrated_id: None,
            path_picker: None,
            open_field: None,
            confirm_delete_field: None,
            field_name: ui::input(window, cx, "Field name", ""),
            field_locations: Vec::new(),
            field_script: {
                let ed = cx.new(|cx| {
                    EditorState::new(window, cx)
                        .language("javascript")
                        .line_number(true)
                        .searchable(true)
                        .replaceable(true)
                        .soft_wrap(true)
                        .scroll_bounce(false)
                        .scroll_beyond_last_line(Some(0))
                        .context_menu(true)
                        .default_value(FIELD_SCRIPT_TEMPLATE)
                });
                ed
            },
            field_script_on: false,
            open_assertion: None,
            confirm_delete_assertion: None,
            a_name: ui::input(window, cx, "Name", ""),
            a_pattern: ui::input(window, cx, "*", ""),
            a_method: ui::input(window, cx, "*", ""),
            a_path: ui::input(window, cx, "$.data.id", ""),
            a_event: ui::input(window, cx, "Event name", ""),
            a_timeout: ui::input(window, cx, "5000", ""),
            repeat_count,
            repeat_interval: ui::input(window, cx, "1000", "1000"),
            repeat_timeout: ui::input(window, cx, "30000", "30000"),
            stop_on_error: true,
            jobs: Vec::new(),
            view_name,
            renaming: None,
            rename: ui::input(window, cx, "New name", ""),
            notes_query,
            note_text: cx.new(|cx| TextareaState::new(window, cx).rows(3).placeholder("Note")),
            capture_picker_scroll: ScrollHandle::new(),
            path_picker_scroll: ScrollHandle::new(),
            parent_scroll: None,
            _subscriptions: vec![
                rerender,
                pick_sub,
                session_sub,
                journey_val_sub,
                repeat_count_sub,
                view_name_sub,
                store_sub,
            ],
        };
        for editor in [
            &this.journey_paths,
            &this.journey_headers,
            &this.field_script,
        ] {
            this._subscriptions
                .push(editor_support::observe_editor_search(editor, window, cx));
        }
        this.reload(window, cx);
        this
    }

    pub fn set_parent_scroll(&mut self, scroll: ScrollHandle) {
        self.parent_scroll = Some(scroll);
    }

    pub fn set_tool(&mut self, tool: ToolId, cx: &mut Context<Self>) {
        self.tool = tool;
        self.confirm_delete_field = None;
        self.confirm_delete_assertion = None;
        self.error.clear();
        self.notice.clear();
        if tool == ToolId::Repeat {
            self.refresh_jobs(cx);
        }
        if tool == ToolId::Sessions {
            self.refresh_sessions(cx);
        }
        if tool == ToolId::Journeys {
            self.refresh_journeys(cx);
        }
        self.path_picker = None;
        cx.notify();
    }

    fn filter_journey_id(&mut self, id: String, cx: &mut Context<Self>) {
        let value = id.trim().to_string();
        if value.is_empty() {
            return;
        }
        let store = crate::store(cx);
        store.update(cx, |s, cx| {
            s.filters.search.open = true;
            s.filters.search.scope = SearchScope::Response;
            s.filters.search.mode = MatchMode::default();
            s.filters.search.text = value;
            s.filters.search.matching_ids = None;
            cx.emit(crate::state::StoreEvent::Changed);
            cx.notify();
        });
        self.notice = "Filtered the traffic table to this journey.".into();
        cx.notify();
    }

    fn apply_journey_filter(&mut self, cx: &mut Context<Self>) {
        let value = ui::value_of(&self.journey_value, cx);
        self.filter_journey_id(value, cx);
    }

    fn save_current_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = ui::value_of(&self.view_name, cx).trim().to_string();
        if name.is_empty() {
            self.error = "Name the filter first.".into();
            cx.notify();
            return;
        }
        let filters = crate::store(cx).read(cx).filters.clone();
        let view = view_from_filters(ui::fresh_id("view"), name, &filters);
        if let Some(c) = self.config.as_mut() {
            c.views.push(view);
        }
        ui::set_input(&self.view_name, "", window, cx);
        self.save_config(cx);
    }

    pub fn is_dirty(&self) -> bool {
        self.config.is_some() && self.config != self.baseline
    }

    fn reload(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let revision = crate::store(cx).read(cx).snapshot.productivity.revision;
        ui::spawn_bridge(
            cx,
            |b| b.get_productivity(),
            move |this: &mut Self, result, cx| match result {
                Ok(config) => {
                    this.baseline = Some(config.clone());
                    this.config = Some(config);
                    this.journey_hydrated = false;
                    this.revision = revision;
                    this.updated_at = chrono::Local::now().format("%H:%M").to_string();
                    if this.tool == ToolId::Journeys {
                        this.refresh_journeys(cx);
                    }
                }
                Err(e) => this.error = e,
            },
        );
        self.refresh_sessions(cx);
        self.refresh_jobs(cx);
    }

    fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        ui::spawn_bridge(
            cx,
            |b| b.sessions_list(),
            |this: &mut Self, r, _| match r {
                Ok(list) => this.sessions = list,
                Err(e) => this.error = e,
            },
        );
    }

    fn refresh_jobs(&mut self, cx: &mut Context<Self>) {
        ui::spawn_bridge(
            cx,
            |b| b.repeat_jobs(),
            |this: &mut Self, r, _| {
                if let Ok(value) = r {
                    this.jobs = value
                        .get("jobs")
                        .and_then(Value::as_array)
                        .cloned()
                        .or_else(|| value.as_array().cloned())
                        .unwrap_or_default();
                }
            },
        );
    }

    fn save_config(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.config.clone() else {
            return;
        };
        let revision = self.revision;
        self.busy = true;
        self.error.clear();
        self.notice.clear();
        let saved = config.clone();
        ui::spawn_bridge(
            cx,
            move |b| b.save_productivity(config, revision),
            move |this: &mut Self, r, _| {
                this.busy = false;
                match r {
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

    fn selected_record(&self, cx: &gpui_kit::App) -> Option<Value> {
        self.record_value(None, cx)
    }

    /// The serialized capture `id`, or the one focused in the main window.
    fn record_value(&self, id: Option<String>, cx: &gpui_kit::App) -> Option<Value> {
        let id = id.or_else(|| crate::store(cx).read(cx).selection.focused_id.clone())?;
        let record = crate::bridge(cx).get_record_detail(id).ok()??;
        serde_json::to_value(record).ok()
    }

    /// Select a capture in the main window's table.
    fn focus_record(&self, id: String, cx: &mut Context<Self>) {
        let store = crate::store(cx);
        store.update(cx, |s, cx| {
            s.update_table_selection(crate::state::SelectionInput::Click {
                id: id.clone(),
                shift: false,
                toggle: false,
            });
            cx.emit(crate::state::StoreEvent::RecordInvalidated(id));
            cx.notify();
        });
    }

    // --- shared capture picker ---------------------------------------------------------

    fn set_preview(&mut self, id: String, _: &mut Window, cx: &mut Context<Self>) {
        self.preview_id = Some(id);
        cx.notify();
    }

    fn set_repeat_target(&mut self, id: String, _: &mut Window, cx: &mut Context<Self>) {
        self.repeat_id = Some(id);
        cx.notify();
    }

    fn set_note_target(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        // Prefill with the capture's existing note so "Save note and highlight" edits it.
        let note = crate::store(cx)
            .read(cx)
            .row_by_id(&id)
            .and_then(|r| r.annotation.as_ref())
            .map(|a| a.note.clone())
            .unwrap_or_default();
        self.note_text
            .update(cx, |s, cx| s.set_value(note, window, cx));
        self.note_hydrated_id = Some(id.clone());
        self.note_id = Some(id);
        cx.notify();
    }

    fn pick_path(
        &mut self,
        target: PickTarget,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match target {
            PickTarget::Location(index) => {
                if let Some(row) = self.field_locations.get(index) {
                    ui::set_input(&row.path, path, window, cx);
                }
            }
            PickTarget::Assertion => ui::set_input(&self.a_path, path, window, cx),
        }
        self.path_picker = None;
        cx.notify();
    }

    /// Electron's `CapturePicker`: Search + Errors + Use selected, then the most recent matches.
    /// `selected` is the currently chosen capture; `on_pick` stores a choice.
    fn render_capture_picker(
        &self,
        id_prefix: &'static str,
        selected: Option<String>,
        on_pick: fn(&mut Self, String, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let query = ui::value_of(&self.pick_query, cx);
        let filtering = !query.trim().is_empty() || self.pick_errors;
        let (focused, rows) = {
            let store = crate::store(cx).read(cx);
            let mut rows: Vec<(String, String, String, Option<u16>, f64)> = store
                .snapshot
                .records
                .iter()
                .filter(|r| r.kind != "tunnel")
                .filter(|r| {
                    !self.pick_errors
                        || r.error.is_some()
                        || r.status_code.is_some_and(|s| s >= 400)
                })
                .filter(|r| ui::matches_list_search(&query, &[&r.url, &r.method]))
                .map(|r| {
                    (
                        r.id.clone(),
                        r.method.clone(),
                        r.url.clone(),
                        r.status_code,
                        r.started_at,
                    )
                })
                .collect();
            rows.sort_by(|a, b| b.4.total_cmp(&a.4));
            rows.truncate(12);
            (store.selection.focused_id.clone(), rows)
        };
        let mut list = div()
            .id(SharedString::from(format!("{id_prefix}-list")))
            .flex()
            .flex_col()
            .max_h(px(190.0))
            // `overflow_hidden` sets both axes, so it must come before the scroll axis override.
            .overflow_hidden()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.capture_picker_scroll)
            .rounded(px(radii::CARD))
            .border_1()
            .border_color(p.line.to_hsla());
        if rows.is_empty() {
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(space::SM))
                    .py(px(space::XL))
                    .px(px(space::LG))
                    .child(ui::icon(IconName::Search, 16.0, p.muted))
                    .child(ui::muted(
                        if filtering {
                            "No matching captures"
                        } else {
                            "No captures yet"
                        },
                        &p,
                    ))
                    .when(filtering, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("{id_prefix}-clear")))
                                .small()
                                .label("Reset filter")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    ui::set_input(&this.pick_query, "", window, cx);
                                    this.pick_errors = false;
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        for (index, (id, method, url, status, _)) in rows.into_iter().enumerate() {
            let is_selected = selected.as_deref() == Some(id.as_str());
            let pick = id.clone();
            let tip = format!("{method} {url}");
            list = list.child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-{id}")))
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .px(px(space::MD))
                    .h(px(26.0))
                    .flex_none()
                    .text_size(px(typography::TOOLBAR_LABEL))
                    .cursor_pointer()
                    .tooltip_text(tip)
                    .bg(if is_selected {
                        p.selection.to_hsla()
                    } else if index % 2 == 1 {
                        p.row_b.to_hsla()
                    } else {
                        p.row_a.to_hsla()
                    })
                    .when(is_selected, |d| {
                        d.text_color(p.selection_text.to_hsla())
                            .hover(|s| s.bg(p.selection_hover.to_hsla()))
                    })
                    .when(!is_selected, |d| d.hover(|s| s.bg(p.row_hover.to_hsla())))
                    .child(
                        div()
                            .flex_none()
                            .w(px(46.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.method_color(&method).to_hsla())
                            .child(SharedString::from(method)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .child(SharedString::from(short_path(&url))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(36.0))
                            .flex()
                            .justify_end()
                            .text_color(p.status_color(status).to_hsla())
                            .child(SharedString::from(
                                status.map(|s| s.to_string()).unwrap_or_else(|| "—".into()),
                            )),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        on_pick(this, pick.clone(), window, cx)
                    })),
            );
        }
        let use_selected = focused.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(Input::new(&self.pick_query)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{id_prefix}-errors")))
                            .label("Errors")
                            .small()
                            .selected(self.pick_errors)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pick_errors = !this.pick_errors;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{id_prefix}-use")))
                            .label("Use selected")
                            .small()
                            .disabled(focused.is_none())
                            .when(focused.is_some(), |b| b.cursor_pointer())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(id) = use_selected.clone() {
                                    on_pick(this, id, window, cx);
                                }
                            })),
                    ),
            )
            .child(ui::nested_scroll_box(
                self.capture_picker_scroll.clone(),
                list,
            ))
            .into_any_element()
    }

    /// Electron's `PathPicker`: the leaves of the chosen capture, click one to fill the path.
    fn render_path_picker(
        &self,
        source: &str,
        target: PickTarget,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let record = self.record_value(self.preview_id.clone(), cx);
        let leaves: Vec<(String, String)> = match record {
            None => Vec::new(),
            Some(record) => {
                let first_json =
                    |text: Option<&str>| text.and_then(|t| serde_json::from_str::<Value>(t).ok());
                match source {
                    "request" | "response" => first_json(
                        record
                            .get(source)
                            .and_then(|m| m.get("body"))
                            .and_then(Value::as_str),
                    )
                    .map(|doc| flatten_json_paths(&doc, 60))
                    .unwrap_or_default(),
                    "event" => record
                        .get("events")
                        .and_then(Value::as_array)
                        .and_then(|events| {
                            events
                                .iter()
                                .find_map(|e| first_json(e.get("data").and_then(Value::as_str)))
                        })
                        .map(|doc| flatten_json_paths(&doc, 60))
                        .unwrap_or_default(),
                    other => {
                        let message = if other.starts_with("request") {
                            "request"
                        } else {
                            "response"
                        };
                        record
                            .get(message)
                            .and_then(|m| m.get("headers"))
                            .and_then(Value::as_array)
                            .map(|pairs| {
                                pairs
                                    .iter()
                                    .filter_map(Value::as_array)
                                    .filter_map(|pair| {
                                        Some((
                                            pair.first()?.as_str()?.to_string(),
                                            pair.get(1)?
                                                .as_str()
                                                .unwrap_or("")
                                                .chars()
                                                .take(40)
                                                .collect::<String>(),
                                        ))
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    }
                }
            }
        };
        let mut list = div()
            .id("path-picker-list")
            .flex()
            .flex_col()
            .max_h(px(170.0))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.path_picker_scroll);
        if leaves.is_empty() {
            list = list.child(tool_empty(
                IconName::Search,
                "Nothing to pick in this capture",
                &p,
            ));
        }
        for (index, (path, sample)) in leaves.into_iter().enumerate() {
            let pick = path.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("path-pick-{index}")))
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .px(px(space::MD))
                    .py(px(space::XS))
                    .rounded(px(radii::BADGE))
                    .text_size(px(typography::H3))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover.to_hsla()))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(260.0))
                            .truncate()
                            .font_family(ui::mono(cx))
                            .child(SharedString::from(path)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_color(p.muted.to_hsla())
                            .child(SharedString::from(sample)),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.pick_path(target, pick.clone(), window, cx)
                    })),
            );
        }
        let panel = div()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .p(px(space::MD))
            .rounded(px(radii::CARD))
            .border_1()
            .border_color(p.accent.mix(p.line, 35.0).to_hsla())
            .bg(p.panel.to_hsla())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::MD))
                    .child(ui::muted("Pick a path from a recent capture", &p))
                    .child(
                        Button::new("path-picker-close")
                            .icon(IconName::X)
                            .small()
                            .ghost()
                            .tooltip("Close picker")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.path_picker = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                self.render_capture_picker(
                    "ppick",
                    self.preview_id
                        .clone()
                        .or_else(|| crate::store(cx).read(cx).selection.focused_id.clone()),
                    Self::set_preview,
                    cx,
                ),
            )
            .child(ui::nested_scroll_box(self.path_picker_scroll.clone(), list));
        fade_slide_down(
            panel,
            SharedString::from(format!("path-picker-{target:?}")),
            motion::MENU_SLIDE_PX,
            motion::CONTENT_SWAP_MS,
        )
        .into_any_element()
    }

    // --- journeys data ------------------------------------------------------------------

    /// Re-group the most recent captures with the current (draft) correlation keys.
    fn refresh_journeys(&mut self, cx: &mut Context<Self>) {
        let Some(config) = self.config.clone() else {
            return;
        };
        let rows: Vec<JourneyRow> = {
            let store = crate::store(cx).read(cx);
            let mut rows: Vec<JourneyRow> = store
                .snapshot
                .records
                .iter()
                .filter(|r| r.kind != "tunnel")
                .map(|r| JourneyRow {
                    id: r.id.clone(),
                    method: r.method.clone(),
                    url: r.url.clone(),
                    started_at: r.started_at,
                    duration_ms: r.duration_ms,
                })
                .collect();
            rows.sort_by(|a, b| b.started_at.total_cmp(&a.started_at));
            rows.truncate(JOURNEY_SCAN_LIMIT);
            rows
        };
        let bridge = crate::bridge(cx);
        let details: Vec<streamglass_core::CaptureRecord> = rows
            .iter()
            .filter_map(|r| bridge.get_record_detail(r.id.clone()).ok().flatten())
            .collect();
        let refs: Vec<&streamglass_core::CaptureRecord> = details.iter().collect();
        let by_id: HashMap<&str, &JourneyRow> = rows.iter().map(|r| (r.id.as_str(), r)).collect();
        let mut journeys: Vec<JourneyView> = Vec::new();
        let mut correlated: std::collections::HashSet<String> = std::collections::HashSet::new();
        for cluster in streamglass_core::group_journeys(&refs, &config) {
            if cluster.record_ids.len() < 2 {
                continue;
            }
            let members: Vec<JourneyRow> = cluster
                .record_ids
                .iter()
                .filter_map(|id| by_id.get(id.as_str()).map(|r| (*r).clone()))
                .collect();
            let started_at = members
                .iter()
                .map(|r| r.started_at)
                .fold(f64::INFINITY, f64::min);
            let span_ms = members
                .iter()
                .map(|r| (r.started_at - started_at) * 1000.0 + r.duration_ms.unwrap_or(0.0))
                .fold(1.0, f64::max);
            correlated.extend(cluster.record_ids.iter().cloned());
            journeys.push(JourneyView {
                correlation_id: cluster.correlation_id,
                rows: members,
                started_at,
                span_ms,
            });
        }
        journeys.sort_by(|a, b| b.started_at.total_cmp(&a.started_at));
        self.uncorrelated = rows
            .iter()
            .filter(|r| !correlated.contains(&r.id))
            .take(100)
            .cloned()
            .collect();
        self.journeys = journeys;
        self.updated_at = chrono::Local::now().format("%H:%M").to_string();
        cx.notify();
    }

    /// `Detect keys`: look for `searchId`-like fields and `x-request-id`-like headers.
    fn detect_keys(&mut self, cx: &mut Context<Self>) {
        let (focused, mut recent) = {
            let store = crate::store(cx).read(cx);
            let mut recent: Vec<(String, f64)> = store
                .snapshot
                .records
                .iter()
                .filter(|r| r.kind != "tunnel")
                .map(|r| (r.id.clone(), r.started_at))
                .collect();
            recent.sort_by(|a, b| b.1.total_cmp(&a.1));
            (store.selection.focused_id.clone(), recent)
        };
        let mut ids: Vec<String> = focused.iter().cloned().collect();
        ids.extend(
            recent
                .drain(..)
                .map(|(id, _)| id)
                .filter(|id| !focused.as_ref().is_some_and(|f| f == id)),
        );
        ids.truncate(if focused.is_some() {
            DETECT_SCAN_LIMIT + 1
        } else {
            DETECT_SCAN_LIMIT
        });
        let bridge = crate::bridge(cx);
        let loaded: Vec<Value> = ids
            .iter()
            .filter_map(|id| bridge.get_record_detail(id.clone()).ok().flatten())
            .filter_map(|r| serde_json::to_value(r).ok())
            .collect();
        self.suggestion_source = if focused.is_some() && loaded.len() <= 1 {
            "the selected".into()
        } else {
            format!("the {} most recent", loaded.len())
        };
        self.suggestions = Some(detect_correlation_keys(&loaded));
        cx.notify();
    }

    // --- sessions -----------------------------------------------------------

    fn render_sessions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let has_name = !ui::value_of(&self.session_name, cx).trim().is_empty();
        let browsing_id = self.browsing.as_ref().map(|(id, _, _)| id.clone());
        let mut col = div().flex().flex_col().gap(px(space::MD)).child(
            div()
                .flex()
                .items_end()
                .gap(px(space::MD))
                .child(div().flex_1().min_w(px(0.0)).child(ui::field(
                    "Session name",
                    Input::new(&self.session_name),
                    &p,
                )))
                .child(
                    Button::new("session-save")
                        .px(px(space::LG))
                        .label("Save current captures")
                        .when(has_name || self.sessions.is_empty(), |b| b.primary())
                        .disabled(self.busy)
                        .when(!self.busy, |b| b.cursor_pointer())
                        .on_click(cx.listener(|this, _, window, cx| {
                            let name = ui::value_of(&this.session_name, cx);
                            let name = if name.trim().is_empty() {
                                chrono::Local::now()
                                    .format("Session %Y-%m-%d %H:%M")
                                    .to_string()
                            } else {
                                name
                            };
                            ui::set_input(&this.session_name, "", window, cx);
                            ui::spawn_bridge(
                                cx,
                                move |b| b.sessions_save(name),
                                |this: &mut Self, r, cx| match r {
                                    Ok(meta) => {
                                        this.notice = format!(
                                            "Saved {} ({} requests).",
                                            meta.name, meta.record_count
                                        );
                                        this.refresh_sessions(cx);
                                    }
                                    Err(e) => this.error = e,
                                },
                            );
                        })),
                )
                .child(
                    Button::new("session-import")
                        .label("Import session…")
                        .px(px(space::LG))
                        .cursor_pointer()
                        .on_click(cx.listener(|_, _, _, cx| {
                            let paths = cx.prompt_for_paths(PathPromptOptions {
                                files: true,
                                directories: false,
                                multiple: false,
                                prompt: Some("Import session".into()),
                            });
                            cx.spawn(async move |this, cx| {
                                let Ok(Ok(Some(paths))) = paths.await else {
                                    return;
                                };
                                let Some(path) = paths.into_iter().next() else {
                                    return;
                                };
                                let bytes = cx
                                    .background_executor()
                                    .spawn(async move { std::fs::read(path) })
                                    .await;
                                let _ = this.update(cx, |this, cx| match bytes {
                                    Ok(bytes) => ui::spawn_bridge(
                                        cx,
                                        move |b| b.sessions_import(bytes),
                                        |this: &mut Self, r, cx| match r {
                                            Ok(meta) => {
                                                this.notice = format!("Imported {}.", meta.name);
                                                this.refresh_sessions(cx);
                                            }
                                            Err(e) => this.error = e,
                                        },
                                    ),
                                    Err(e) => this.error = e.to_string(),
                                });
                            })
                            .detach();
                        })),
                ),
        );
        if self.sessions.is_empty() {
            col = col.child(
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
                    .child(ui::icon(IconName::Archive, 24.0, p.muted))
                    .child(
                        div()
                            .text_size(px(typography::CONFIRM_TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("No saved sessions yet"),
                    )
                    .child(ui::muted(
                        "Archive current captures as a snapshot to browse, export, or compare against live traffic.",
                        &p,
                    )),
            );
        }
        for meta in self.sessions.clone() {
            let (id1, id2, id3) = (meta.id.clone(), meta.id.clone(), meta.id.clone());
            let (name_browse, name_del) = (meta.name.clone(), meta.name.clone());
            let is_browsing = browsing_id.as_deref() == Some(meta.id.as_str());
            col = col.child(
                ui::card(&p)
                    .when(is_browsing, |d| {
                        d.border_color(p.accent.mix(p.line, 45.0).to_hsla())
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(space::XXS))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(space::SM))
                                            .child(
                                                div()
                                                    .truncate()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .child(meta.name.clone()),
                                            )
                                            .when(is_browsing, |d| {
                                                d.child(ui::pill("Open", p.accent, &p))
                                            }),
                                    )
                                    .child(ui::muted(
                                        format!(
                                            "{} requests · {}",
                                            meta.record_count,
                                            ui::format_bytes(meta.bytes)
                                        ),
                                        &p,
                                    )),
                            )
                            .child(
                                Button::new(SharedString::from(format!("s-open-{}", meta.id)))
                                    .label(if is_browsing { "Close" } else { "Browse" })
                                    .small()
                                    .selected(is_browsing)
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_browsing {
                                            this.browsing = None;
                                            cx.notify();
                                            return;
                                        }
                                        let id = id1.clone();
                                        let session_name = name_browse.clone();
                                        ui::spawn_bridge(
                                            cx,
                                            move |b| b.sessions_get(id.clone()).map(|v| (id, v)),
                                            move |this: &mut Self, r, _| match r {
                                                Ok((id, value)) => {
                                                    let records = value
                                                        .get("records")
                                                        .and_then(Value::as_array)
                                                        .cloned()
                                                        .unwrap_or_default();
                                                    this.browsing =
                                                        Some((id, session_name, records));
                                                }
                                                Err(e) => this.error = e,
                                            },
                                        );
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("s-export-{}", meta.id)))
                                    .label("Export…")
                                    .small()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        let id = id2.clone();
                                        ui::spawn_bridge(
                                            cx,
                                            move |b| b.sessions_export(id),
                                            |_: &mut Self, r, cx| {
                                                if let Ok(payload) = r {
                                                    save_payload(
                                                        payload.suggested_name,
                                                        payload.bytes,
                                                        cx,
                                                    );
                                                }
                                            },
                                        );
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("s-del-{}", meta.id)))
                                    .label("Delete")
                                    .small()
                                    .ghost()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |_, _, window, cx| {
                                        let id = id3.clone();
                                        let name = name_del.clone();
                                        let answer = window.prompt(
                                            PromptLevel::Warning,
                                            &format!("Delete session “{name}”?"),
                                            Some("The saved archive is permanently removed. Live captures are not affected."),
                                            &["Delete", "Cancel"],
                                            cx,
                                        );
                                        cx.spawn(async move |this, cx| {
                                            if answer.await == Ok(0) {
                                                let _ = this.update(cx, |_, cx| {
                                                    ui::spawn_bridge(
                                                        cx,
                                                        move |b| b.sessions_delete(id),
                                                        move |this: &mut Self, r, cx| match r {
                                                            Ok(()) => {
                                                                this.notice =
                                                                    format!("Deleted {name}.");
                                                                this.browsing = None;
                                                                this.refresh_sessions(cx);
                                                            }
                                                            Err(e) => this.error = e,
                                                        },
                                                    );
                                                });
                                            }
                                        })
                                        .detach();
                                    })),
                            ),
                    ),
            );
        }
        if let Some((id, session_name, records)) = self.browsing.clone() {
            let mut list = ui::card(&p)
                .gap(px(space::SM))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(space::SM))
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(SharedString::from(session_name)),
                                )
                                .child(ui::muted(
                                    format!("{} requests · read-only", records.len()),
                                    &p,
                                )),
                        )
                        .child(
                            Button::new("s-browse-close")
                                .icon(IconName::X)
                                .small()
                                .ghost()
                                .tooltip("Close archive")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.browsing = None;
                                    cx.notify();
                                })),
                        ),
                )
                .child(ui::divider(&p));
            let mut rows_box = div()
                .flex()
                .flex_col()
                .rounded(px(radii::BADGE))
                .overflow_hidden();
            for (index, record) in records.iter().take(300).enumerate() {
                let method = record
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let url = record
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let status_num = record
                    .get("statusCode")
                    .and_then(Value::as_u64)
                    .map(|s| s as u16);
                let status = status_num
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "—".into());
                let rec = record.clone();
                let label = format!("{method} {url}");
                let tip = label.clone();
                rows_box = rows_box.child(
                    div()
                        .id(SharedString::from(format!("s-row-{id}-{index}")))
                        .flex()
                        .gap(px(space::MD))
                        .px(px(space::SM))
                        .py(px(space::XS))
                        .items_center()
                        .text_size(px(typography::TOOLBAR_LABEL))
                        .tooltip_text(tip)
                        .bg(if index % 2 == 1 {
                            p.row_b.to_hsla()
                        } else {
                            p.row_a.to_hsla()
                        })
                        .hover(|s| s.bg(p.row_hover.to_hsla()))
                        .child(
                            div()
                                .flex_none()
                                .w(px(52.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.method_color(&method).to_hsla())
                                .child(SharedString::from(method.clone())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .child(SharedString::from(url)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(36.0))
                                .flex()
                                .justify_end()
                                .text_color(p.status_color(status_num).to_hsla())
                                .child(SharedString::from(status)),
                        )
                        .child(
                            Button::new(SharedString::from(format!("s-cmp-{id}-{index}")))
                                .label("Compare with live")
                                .small()
                                .cursor_pointer()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(DailyEvent::CompareArchived {
                                        label: label.clone(),
                                        record: rec.clone(),
                                    })
                                })),
                        ),
                );
            }
            if records.len() > 300 {
                rows_box =
                    rows_box.child(div().px(px(space::SM)).py(px(space::XS)).child(ui::muted(
                        format!("Showing first 300 of {} requests", records.len()),
                        &p,
                    )));
            }
            list = list.child(rows_box);
            col = col.child(fade_slide_down(
                list,
                SharedString::from(format!("session-browse-{id}")),
                motion::MENU_SLIDE_PX,
                motion::CONTENT_SWAP_MS,
            ));
        }
        col.into_any_element()
    }

    // --- journeys -----------------------------------------------------------

    fn render_journeys(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        if !self.journey_hydrated {
            self.journey_hydrated = true;
            let (paths, headers) = (
                config.journey.paths.join("\n"),
                config.journey.headers.join("\n"),
            );
            self.journey_paths
                .update(cx, |s, cx| s.set_value(paths, window, cx));
            self.journey_headers
                .update(cx, |s, cx| s.set_value(headers, window, cx));
            ui::set_input(
                &self.journey_inventory,
                config.journey.inventory_path.clone(),
                window,
                cx,
            );
        }
        let no_keys = config.journey.paths.is_empty() && config.journey.headers.is_empty();
        let settings_open = self.settings_open || no_keys;
        let has_records = !crate::store(cx).read(cx).snapshot.records.is_empty();
        let mono = ui::mono(cx);

        // `Updated HH:MM` + Refresh + Detect keys.
        let status = div()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .child(div().flex_1().min_w(px(0.0)).child(ui::muted(
                if self.updated_at.is_empty() {
                    "Not loaded".to_string()
                } else {
                    format!("Updated {}", self.updated_at)
                },
                &p,
            )))
            .child(
                Button::new("journey-refresh")
                    .label("Refresh")
                    .small()
                    .disabled(!has_records)
                    .when(has_records, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_journeys(cx))),
            )
            .child(
                Button::new("journey-detect")
                    .label("Detect keys")
                    .small()
                    .when(self.journeys.is_empty(), |b| b.primary())
                    .disabled(!has_records)
                    .when(has_records, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _, _, cx| this.detect_keys(cx))),
            );

        // Collapsible `Correlation settings`.
        let mut settings = div().flex().flex_col().gap(px(space::MD)).child(
            disclosure(
                "journey-settings",
                settings_open,
                "Correlation settings",
                &p,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.settings_open = !this.settings_open;
                cx.notify();
            })),
        );
        if settings_open {
            settings = settings.child(
                ui::card(&p)
                    .child(ui::field(
                        "Correlation JSONPaths (one per line)",
                        div().h(px(88.0)).flex_none().overflow_hidden().child(
                            editor_support::wrap_editor(
                                &self.journey_paths,
                                Editor::new(&self.journey_paths)
                                    .h(px(88.0))
                                    .aria_label("Correlation JSONPaths"),
                                self.parent_scroll.clone(),
                            ),
                        ),
                        &p,
                    ))
                    .child(ui::field(
                        "Correlation headers (one per line)",
                        div().h(px(72.0)).flex_none().overflow_hidden().child(
                            editor_support::wrap_editor(
                                &self.journey_headers,
                                Editor::new(&self.journey_headers)
                                    .h(px(72.0))
                                    .aria_label("Correlation headers"),
                                self.parent_scroll.clone(),
                            ),
                        ),
                        &p,
                    ))
                    .child(ui::field(
                        "Inventory path",
                        Input::new(&self.journey_inventory),
                        &p,
                    ))
                    .child(
                        div().child(
                            Button::new("journey-apply")
                                .label("Use these keys")
                                .small()
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let lines = |s: String| {
                                        s.lines()
                                            .map(str::trim)
                                            .filter(|l| !l.is_empty())
                                            .map(str::to_string)
                                            .collect::<Vec<_>>()
                                    };
                                    let paths =
                                        lines(this.journey_paths.read(cx).value().to_string());
                                    let headers =
                                        lines(this.journey_headers.read(cx).value().to_string());
                                    let inventory = ui::value_of(&this.journey_inventory, cx);
                                    if let Some(c) = this.config.as_mut() {
                                        c.journey.paths = paths;
                                        c.journey.headers = headers;
                                        c.journey.inventory_path = inventory.trim().to_string();
                                    }
                                    this.refresh_journeys(cx);
                                })),
                        ),
                    ),
            );
        }

        // `Suggested keys` from `Detect keys`.
        let suggestions = self.suggestions.clone().map(|items| {
            if items.is_empty() {
                return tool_empty(
                    IconName::Search,
                    "No searchId, requestId, traceId or similar found",
                    &p,
                )
                .into_any_element();
            }
            let mut list = ui::card(&p).child(ui::muted(
                format!("Suggested keys · from {}", self.suggestion_source),
                &p,
            ));
            for (index, item) in items.into_iter().enumerate() {
                let added = if item.kind == "path" {
                    config.journey.paths.contains(&item.key)
                } else {
                    config.journey.headers.contains(&item.key)
                };
                let (kind, key) = (item.kind, item.key.clone());
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .font_family(mono.clone())
                                .text_size(px(typography::H3))
                                .child(SharedString::from(item.key.clone())),
                        )
                        .child(ui::muted(
                            format!(
                                "{} · {}×",
                                if item.kind == "path" {
                                    "JSON"
                                } else {
                                    "header"
                                },
                                item.count
                            ),
                            &p,
                        ))
                        .child(
                            Button::new(SharedString::from(format!("key-add-{index}")))
                                .label(if added { "Added" } else { "Add" })
                                .small()
                                .disabled(added)
                                .when(!added, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(c) = this.config.as_mut() {
                                        let target = if kind == "path" {
                                            &mut c.journey.paths
                                        } else {
                                            &mut c.journey.headers
                                        };
                                        if !target.contains(&key) {
                                            target.push(key.clone());
                                        }
                                        let (paths, headers) = (
                                            c.journey.paths.join("\n"),
                                            c.journey.headers.join("\n"),
                                        );
                                        this.journey_paths
                                            .update(cx, |s, cx| s.set_value(paths, window, cx));
                                        this.journey_headers
                                            .update(cx, |s, cx| s.set_value(headers, window, cx));
                                    }
                                    this.refresh_journeys(cx);
                                })),
                        ),
                );
            }
            list.into_any_element()
        });

        // Correlated journeys with waterfall timelines.
        let mut journeys = div().flex().flex_col().gap(px(space::MD));
        if self.journeys.is_empty() {
            journeys = journeys.child(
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
                    .child(ui::icon(IconName::Route, 24.0, p.muted))
                    .child(
                        div()
                            .text_size(px(typography::CONFIRM_TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(if no_keys {
                                "No correlation keys configured"
                            } else {
                                "No journeys grouped yet"
                            }),
                    )
                    .child(ui::muted(
                        "Requests sharing a correlation ID (such as searchId or x-request-id) are grouped into one timeline.",
                        &p,
                    ))
                    .when(has_records, |d| {
                        d.child(
                            div().pt(px(space::XS)).child(
                                Button::new("journey-empty-detect")
                                    .primary()
                                    .label("Detect keys from recent traffic")
                                    .px(px(space::LG))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| this.detect_keys(cx))),
                            ),
                        )
                    }),
            );
        }
        for (j_index, journey) in self.journeys.iter().take(20).enumerate() {
            let short: String = journey.correlation_id.chars().take(12).collect();
            let full_id = journey.correlation_id.clone();
            let copy_id = full_id.clone();
            let filter_id = full_id.clone();
            let mut card = ui::card(&p).min_w(px(0.0)).child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .child(
                        div()
                            .id(SharedString::from(format!("jr-id-{j_index}")))
                            .font_family(mono.clone())
                            .font_weight(FontWeight::SEMIBOLD)
                            .tooltip_text(full_id)
                            .child(SharedString::from(short)),
                    )
                    .child(ui::muted(
                        format!(
                            "{} requests · {:.0} ms",
                            journey.rows.len(),
                            journey.span_ms
                        ),
                        &p,
                    ))
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("jr-copy-{j_index}")))
                            .icon(IconName::Copy)
                            .small()
                            .ghost()
                            .tooltip("Copy correlation ID")
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                ui::copy_text(copy_id.clone(), cx);
                                this.notice = "Correlation ID copied.".into();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("jr-filter-{j_index}")))
                            .label("Filter")
                            .small()
                            .ghost()
                            .tooltip("Filter traffic table to this journey")
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.filter_journey_id(filter_id.clone(), cx)
                            })),
                    ),
            );
            for row in journey.rows.iter().take(12) {
                let offset = (((row.started_at - journey.started_at) * 1000.0) / journey.span_ms)
                    .clamp(0.0, 1.0) as f32;
                let width = (row.duration_ms.unwrap_or(0.0) / journey.span_ms)
                    .clamp(0.02, (1.0 - offset as f64).max(0.02))
                    as f32;
                let id = row.id.clone();
                let tip = format!("{} {}", row.method, row.url);
                card = card.child(
                    div()
                        .id(SharedString::from(format!(
                            "jr-{}-{}",
                            journey.correlation_id, row.id
                        )))
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .h(px(22.0))
                        .px(px(space::XS))
                        .rounded(px(radii::BADGE))
                        .text_size(px(typography::H3))
                        .cursor_pointer()
                        .tooltip_text(tip)
                        .hover(|s| s.bg(p.hover.to_hsla()))
                        .child(
                            div()
                                .flex_none()
                                .w(px(40.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.method_color(&row.method).to_hsla())
                                .child(SharedString::from(row.method.clone())),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(150.0))
                                .truncate()
                                .child(SharedString::from(short_path(&row.url))),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .h(px(6.0))
                                .relative()
                                .rounded(px(3.0))
                                .bg(p.raised.to_hsla())
                                .child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .h_full()
                                        .left(gpui_kit::relative(offset))
                                        .w(gpui_kit::relative(width))
                                        .rounded(px(3.0))
                                        .bg(p.accent.to_hsla()),
                                ),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(52.0))
                                .flex()
                                .justify_end()
                                .text_color(p.muted.to_hsla())
                                .child(SharedString::from(
                                    row.duration_ms
                                        .map(|d| format!("{d:.0} ms"))
                                        .unwrap_or_else(|| "—".into()),
                                )),
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.focus_record(id.clone(), cx)),
                        ),
                );
            }
            if journey.rows.len() > 12 {
                card = card.child(ui::muted(
                    format!("+{} more requests", journey.rows.len() - 12),
                    &p,
                ));
            }
            journeys = journeys.child(card);
        }

        // `N uncorrelated` table.
        let mut uncorrelated = div().flex().flex_col().gap(px(space::XS)).child(
            disclosure(
                "journey-uncorrelated",
                self.uncorrelated_open,
                format!("{} uncorrelated", self.uncorrelated.len()),
                &p,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.uncorrelated_open = !this.uncorrelated_open;
                cx.notify();
            })),
        );
        if self.uncorrelated_open {
            for row in self.uncorrelated.iter().take(50) {
                let id = row.id.clone();
                let tip = format!("{} {}", row.method, row.url);
                uncorrelated = uncorrelated.child(
                    div()
                        .id(SharedString::from(format!("unc-{}", row.id)))
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .px(px(space::XS))
                        .py(px(space::XXS))
                        .rounded(px(radii::BADGE))
                        .text_size(px(typography::H3))
                        .cursor_pointer()
                        .tooltip_text(tip)
                        .hover(|s| s.bg(p.hover.to_hsla()))
                        .child(
                            div()
                                .flex_none()
                                .w(px(40.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(p.method_color(&row.method).to_hsla())
                                .child(SharedString::from(row.method.clone())),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .child(SharedString::from(short_path(&row.url))),
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.focus_record(id.clone(), cx)),
                        ),
                );
            }
        }

        let find_empty = ui::value_of(&self.journey_value, cx).trim().is_empty();
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
            .child(status)
            .child(settings)
            .children(suggestions)
            .child(journeys)
            .child(uncorrelated)
            .child(ui::h3("Find a journey", &p))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(Input::new(&self.journey_value)),
                    )
                    .child(
                        Button::new("journey-find")
                            .label("Show matching requests")
                            .small()
                            .disabled(find_empty)
                            .when(!find_empty, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| this.apply_journey_filter(cx))),
                    ),
            )
            .into_any_element()
    }

    // --- custom fields --------------------------------------------------------

    fn open_field_editor(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_delete_field = None;
        self.path_picker = None;
        self.open_field = id.clone();
        self.field_locations.clear();
        let Some(field) = id.and_then(|id| {
            self.config
                .as_ref()?
                .fields
                .iter()
                .find(|f| f.id == id)
                .cloned()
        }) else {
            cx.notify();
            return;
        };
        ui::set_input(&self.field_name, field.name.clone(), window, cx);
        for loc in &field.locations {
            let row = LocationRow {
                source: loc.source.clone(),
                path: ui::input(window, cx, "$.data.id", loc.path.clone()),
                pattern: ui::input(window, cx, "*", loc.pattern.clone()),
                method: ui::input(window, cx, "*", loc.method.clone()),
            };
            self.field_locations.push(row);
        }
        self.field_script_on = field
            .script
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let script = field
            .script
            .clone()
            .unwrap_or_else(|| FIELD_SCRIPT_TEMPLATE.to_string());
        self.field_script
            .update(cx, |s, cx| s.set_value(script, window, cx));
        cx.notify();
    }

    fn editor_field(&self, cx: &gpui_kit::App) -> Option<CustomFieldConfig> {
        let id = self.open_field.clone()?;
        let script = self.field_script.read(cx).value().to_string();
        Some(CustomFieldConfig {
            id,
            name: ui::value_of(&self.field_name, cx).trim().to_string(),
            locations: self
                .field_locations
                .iter()
                .map(|l| FieldLocation {
                    pattern: non_empty(ui::value_of(&l.pattern, cx), "*"),
                    method: non_empty(ui::value_of(&l.method, cx), "*").to_uppercase(),
                    source: l.source.clone(),
                    path: ui::value_of(&l.path, cx).trim().to_string(),
                })
                .collect(),
            script: (self.field_script_on && !script.trim().is_empty()).then_some(script),
        })
    }

    fn render_fields(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        let total = config.fields.len();
        let mut col = div().flex().flex_col().gap(px(space::MD)).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(space::MD))
                .child(ui::muted(
                    "Extract JSONPath or header values into the traffic table and inspector.",
                    &p,
                ))
                .child(
                    Button::new("field-add")
                        .icon(IconName::Plus)
                        .label("Add field")
                        .when(total == 0, |b| b.primary())
                        .px(px(space::LG))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            let id = ui::fresh_id("field");
                            if let Some(c) = this.config.as_mut() {
                                c.fields.push(CustomFieldConfig {
                                    id: id.clone(),
                                    name: "New field".into(),
                                    locations: vec![FieldLocation {
                                        pattern: "*".into(),
                                        method: "*".into(),
                                        source: "response".into(),
                                        path: "$.id".into(),
                                    }],
                                    script: None,
                                });
                            }
                            this.open_field_editor(Some(id), window, cx);
                        })),
                ),
        );
        if total == 0 {
            col = col.child(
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
                    .child(ui::icon(IconName::Tags, 24.0, p.muted))
                    .child(
                        div()
                            .text_size(px(typography::CONFIRM_TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("No custom fields yet"),
                    )
                    .child(ui::muted(
                        "Pull IDs, flags, or tokens from request/response bodies and headers into a dedicated column.",
                        &p,
                    ))
                    .child(
                        div().pt(px(space::XS)).child(
                            Button::new("field-empty-add")
                                .primary()
                                .icon(IconName::Plus)
                                .label("Add custom field")
                                .px(px(space::LG))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let id = ui::fresh_id("field");
                                    if let Some(c) = this.config.as_mut() {
                                        c.fields.push(CustomFieldConfig {
                                            id: id.clone(),
                                            name: "New field".into(),
                                            locations: vec![FieldLocation {
                                                pattern: "*".into(),
                                                method: "*".into(),
                                                source: "response".into(),
                                                path: "$.id".into(),
                                            }],
                                            script: None,
                                        });
                                    }
                                    this.open_field_editor(Some(id), window, cx);
                                })),
                        ),
                    ),
            );
        }
        for (index, field) in config.fields.iter().enumerate() {
            let open = self.open_field.as_deref() == Some(field.id.as_str());
            let confirming_delete = self.confirm_delete_field.as_deref() == Some(field.id.as_str());
            let (id1, id2) = (field.id.clone(), field.id.clone());
            let first = index == 0;
            let last = index + 1 >= total;
            let mut card = ui::card(&p)
                .when(open, |d| {
                    d.border_color(p.accent.mix(p.line, 45.0).to_hsla())
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .id(SharedString::from(format!("field-{}", field.id)))
                                .flex_1()
                                .min_w(px(0.0))
                                .px(px(space::XS))
                                .py(px(space::XXS))
                                .rounded(px(radii::BADGE))
                                .hover(|s| s.bg(p.hover.to_hsla()))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .gap(px(space::MD))
                                .child(div().flex_none().child(ui::icon(
                                    if open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    },
                                    13.0,
                                    p.muted,
                                )))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .truncate()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(field.name.clone()),
                                        )
                                        .child(
                                            ui::muted(field_summary(field), &p)
                                                .min_w(px(0.0))
                                                .truncate(),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let next = (this.open_field.as_deref() != Some(id1.as_str()))
                                        .then(|| id1.clone());
                                    this.open_field_editor(next, window, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("f-up-{}", field.id)))
                                .label("↑")
                                .small()
                                .ghost()
                                .tooltip("Move up")
                                .disabled(first)
                                .when(!first, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(c) = this.config.as_mut() {
                                        move_item(&mut c.fields, index, index.saturating_sub(1));
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("f-down-{}", field.id)))
                                .label("↓")
                                .small()
                                .ghost()
                                .tooltip("Move down")
                                .disabled(last)
                                .when(!last, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(c) = this.config.as_mut() {
                                        move_item(&mut c.fields, index, index + 1);
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(if confirming_delete {
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(space::XS))
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "f-del-confirm-{}",
                                        field.id
                                    )))
                                    .label("Delete?")
                                    .small()
                                    .danger()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(c) = this.config.as_mut() {
                                            c.fields.retain(|f| f.id != id2);
                                        }
                                        if this.open_field.as_deref() == Some(id2.as_str()) {
                                            this.open_field = None;
                                        }
                                        this.confirm_delete_field = None;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "f-del-cancel-{}",
                                        field.id
                                    )))
                                    .label("Cancel")
                                    .small()
                                    .ghost()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_delete_field = None;
                                        cx.notify();
                                    })),
                                )
                                .into_any_element()
                        } else {
                            Button::new(SharedString::from(format!("f-del-{}", field.id)))
                                .label("Delete")
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete_field = Some(id2.clone());
                                    cx.notify();
                                }))
                                .into_any_element()
                        }),
                );
            if open {
                card = card.child(self.render_field_editor(cx));
            }
            col = col.child(card);
        }
        if total > 0 {
            col = col.child(self.render_fields_preview(&config, cx));
        }
        col.into_any_element()
    }

    /// `Preview` (`CustomFieldsSection`): the values every field extracts from a chosen capture.
    fn render_fields_preview(
        &mut self,
        config: &ProductivityConfig,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let record = self.record_value(self.preview_id.clone(), cx);
        let current = self
            .preview_id
            .clone()
            .or_else(|| crate::store(cx).read(cx).selection.focused_id.clone());
        let mut values = div().flex().flex_col().gap(px(space::XS));
        match &record {
            None => values = values.child(ui::muted(
                "Select a request in the main window, or pick a capture, to preview its values.",
                &p,
            )),
            Some(record) => {
                for field in &config.fields {
                    let found: Vec<String> = field
                        .locations
                        .iter()
                        .flat_map(|l| preview_location(record, l))
                        .take(6)
                        .collect();
                    values = values.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(120.0))
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(SharedString::from(field.name.clone())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(typography::H3))
                                    .text_color(if found.is_empty() {
                                        p.muted.to_hsla()
                                    } else {
                                        p.text.to_hsla()
                                    })
                                    .child(SharedString::from(if found.is_empty() {
                                        "—".to_string()
                                    } else {
                                        found.join(", ")
                                    })),
                            ),
                    );
                }
            }
        }
        div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .child(ui::h3("Preview", &p))
            .child(self.render_capture_picker("fpick", current, Self::set_preview, cx))
            .child(ui::card(&p).child(values))
            .into_any_element()
    }

    fn render_field_editor(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let script_len = self.field_script.read(cx).value().chars().count();
        let over = self.field_script_on && script_len > FIELD_SCRIPT_LIMIT;
        let loc_count = self.field_locations.len();
        let mut locations = div().flex().flex_col().gap(px(space::SM));
        for (index, row) in self.field_locations.iter().enumerate() {
            let mut sources = div().flex().flex_wrap().gap(px(space::XS));
            for (key, label) in FIELD_SOURCES {
                sources = sources.child(
                    Button::new(SharedString::from(format!("loc-{index}-{key}")))
                        .label(label)
                        .small()
                        .selected(row.source == key)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(r) = this.field_locations.get_mut(index) {
                                r.source = key.into();
                            }
                            cx.notify();
                        })),
                );
            }
            locations = locations.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .p(px(space::MD))
                    .rounded(px(radii::CARD))
                    .border_1()
                    .border_color(p.line_subtle.to_hsla())
                    .bg(p.raised.to_hsla())
                    .child(sources)
                    .child(ui::grid(vec![
                        ui::field(
                            if row.source.ends_with("Header") {
                                "Header name"
                            } else {
                                "JSONPath"
                            },
                            Input::new(&row.path),
                            &p,
                        )
                        .into_any_element(),
                        ui::field("URL pattern", Input::new(&row.pattern), &p).into_any_element(),
                        ui::field("Method", Input::new(&row.method), &p).into_any_element(),
                        div()
                            .h_full()
                            .flex()
                            .items_end()
                            .gap(px(space::SM))
                            .child(
                                Button::new(SharedString::from(format!("loc-pick-{index}")))
                                    .label("Pick from capture")
                                    .small()
                                    .selected(self.path_picker == Some(PickTarget::Location(index)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.path_picker = if this.path_picker
                                            == Some(PickTarget::Location(index))
                                        {
                                            None
                                        } else {
                                            Some(PickTarget::Location(index))
                                        };
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("loc-del-{index}")))
                                    .label("Remove")
                                    .small()
                                    .ghost()
                                    .disabled(loc_count <= 1)
                                    .when(loc_count > 1, |b| b.cursor_pointer())
                                    .tooltip(if loc_count <= 1 {
                                        "At least one location is required"
                                    } else {
                                        "Remove this location"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if index < this.field_locations.len()
                                            && this.field_locations.len() > 1
                                        {
                                            this.field_locations.remove(index);
                                        }
                                        this.path_picker = None;
                                        cx.notify();
                                    })),
                            )
                            .into_any_element(),
                    ]))
                    .when(self.path_picker == Some(PickTarget::Location(index)), |d| {
                        d.child(self.render_path_picker(
                            &row.source,
                            PickTarget::Location(index),
                            cx,
                        ))
                    }),
            );
        }
        let preview: Vec<String> = match (self.editor_field(cx), self.selected_record(cx)) {
            (Some(field), Some(record)) => field
                .locations
                .iter()
                .flat_map(|l| preview_location(&record, l))
                .take(20)
                .collect(),
            _ => Vec::new(),
        };
        let has_selection = crate::store(cx).read(cx).selection.focused_id.is_some();
        let editor_id = self.open_field.clone().unwrap_or_default();
        let editor = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .pt(px(space::MD))
            .child(ui::divider(&p))
            .child(ui::field("Name", Input::new(&self.field_name), &p))
            .child(ui::field("Locations", locations, &p))
            .child(div().child(
                Button::new("loc-add")
                    .icon(IconName::Plus)
                    .label("Add location")
                    .small()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        let row = LocationRow {
                            source: "response".into(),
                            path: ui::input(window, cx, "$.data.id", ""),
                            pattern: ui::input(window, cx, "*", "*"),
                            method: ui::input(window, cx, "*", "*"),
                        };
                        this.field_locations.push(row);
                        cx.notify();
                    })),
            ))
            .child(
                Switch::new("field-script")
                    .small()
                    .label("Transform values with JavaScript")
                    .checked(self.field_script_on)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.field_script_on = *checked;
                        cx.notify();
                    })),
            )
            .when(self.field_script_on, |d| {
                d.child(
                    div()
                        .h(px(150.0))
                        .flex_none()
                        .overflow_hidden()
                        .child(editor_support::wrap_editor(
                            &self.field_script,
                            Editor::new(&self.field_script)
                                .h(px(150.0))
                                .aria_label("Custom field transform script"),
                            self.parent_scroll.clone(),
                        )),
                )
                .child(
                    div()
                        .text_size(px(typography::H3))
                        .text_color(if over {
                            p.danger.to_hsla()
                        } else {
                            p.muted.to_hsla()
                        })
                        .child(SharedString::from(format!(
                            "{script_len} / {FIELD_SCRIPT_LIMIT} characters · onCustomField(values, context) runs in the script sandbox."
                        ))),
                )
            })
            .when(over, |d| {
                d.child(ui::error_text(
                    "The script is longer than 16384 characters.",
                    &p,
                ))
            })
            .child(ui::h3("Preview on selected capture", &p))
            .child(if !has_selection {
                ui::muted("Select a request in the main window to preview its values.", &p)
            } else if preview.is_empty() {
                ui::muted("No values in the selected request.", &p)
            } else {
                preview.into_iter().fold(
                    div().flex().flex_col().gap(px(space::XXS)),
                    |d, v| d.child(ui::code(v, &p, cx)),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .child(
                        Button::new("field-done")
                            .primary()
                            .px(px(space::LG))
                            .label("Done")
                            .disabled(over)
                            .when(!over, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(field) = this.editor_field(cx)
                                    && let Some(c) = this.config.as_mut()
                                    && let Some(slot) =
                                        c.fields.iter_mut().find(|f| f.id == field.id)
                                {
                                    *slot = field;
                                }
                                this.open_field = None;
                                this.path_picker = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("field-cancel")
                            .px(px(space::LG))
                            .label("Cancel")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_field = None;
                                this.path_picker = None;
                                cx.notify();
                            })),
                    ),
            );
        fade_slide_down(
            editor,
            SharedString::from(format!("field-editor-{editor_id}")),
            motion::MENU_SLIDE_PX,
            motion::CONTENT_SWAP_MS,
        )
        .into_any_element()
    }

    // --- assertions -------------------------------------------------------------

    fn open_assertion_editor(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_delete_assertion = None;
        self.path_picker = None;
        self.open_assertion = id.clone();
        let Some(a) = id.and_then(|id| {
            self.config
                .as_ref()?
                .assertions
                .iter()
                .find(|a| a.id == id)
                .cloned()
        }) else {
            cx.notify();
            return;
        };
        ui::set_input(&self.a_name, a.name, window, cx);
        ui::set_input(&self.a_pattern, a.pattern, window, cx);
        ui::set_input(&self.a_method, a.method, window, cx);
        ui::set_input(&self.a_path, a.path, window, cx);
        ui::set_input(&self.a_event, a.event_name, window, cx);
        ui::set_input(&self.a_timeout, a.timeout_ms.to_string(), window, cx);
        cx.notify();
    }

    fn commit_assertion(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.open_assertion.clone() else {
            return;
        };
        let v = |s: &Entity<InputState>| ui::value_of(s, cx);
        let (name, pattern, method, path, event, timeout) = (
            v(&self.a_name),
            v(&self.a_pattern),
            v(&self.a_method),
            v(&self.a_path),
            v(&self.a_event),
            v(&self.a_timeout),
        );
        if let Some(a) = self
            .config
            .as_mut()
            .and_then(|c| c.assertions.iter_mut().find(|a| a.id == id))
        {
            a.name = name;
            a.pattern = non_empty(pattern, "*");
            a.method = non_empty(method, "*").to_uppercase();
            a.path = path;
            a.event_name = event;
            if let Ok(t) = timeout.trim().parse() {
                a.timeout_ms = t;
            }
        }
    }

    fn add_assertion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = ui::fresh_id("check");
        if let Some(c) = self.config.as_mut() {
            c.assertions.push(AssertionConfig {
                id: id.clone(),
                name: "Required field".into(),
                enabled: true,
                pattern: "*".into(),
                method: "*".into(),
                kind: "required-field".into(),
                path: "$.id".into(),
                source: "response".into(),
                event_name: String::new(),
                timeout_ms: 5000,
            });
        }
        self.open_assertion_editor(Some(id), window, cx);
    }

    fn render_assertions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        let (mut pass, mut fail, mut pending, mut unknown) = (0, 0, 0, 0);
        for row in crate::store(cx).read(cx).snapshot.records.iter() {
            if let Some(s) = &row.assertion_summary {
                pass += s.pass;
                fail += s.fail;
                pending += s.pending;
                unknown += s.unknown;
            }
        }
        let total = config.assertions.len();
        let mut col = div().flex().flex_col().gap(px(space::MD)).child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(space::SM))
                .child(ui::pill(
                    format!("{pass} pass"),
                    if pass > 0 { p.assertion_pass } else { p.muted },
                    &p,
                ))
                .child(ui::pill(
                    format!("{fail} fail"),
                    if fail > 0 { p.danger } else { p.muted },
                    &p,
                ))
                .child(ui::pill(
                    format!("{pending} waiting"),
                    if pending > 0 { p.q_warn } else { p.muted },
                    &p,
                ))
                .when(unknown > 0, |d| {
                    d.child(ui::pill(format!("{unknown} unknown"), p.muted, &p))
                })
                .child(div().flex_1())
                .when(!self.updated_at.is_empty(), |d| {
                    d.child(ui::muted(format!("Updated {}", self.updated_at), &p))
                })
                .child(
                    Button::new("assert-add")
                        .icon(IconName::Plus)
                        .label("Add assertion")
                        .when(total == 0, |b| b.primary())
                        .px(px(space::LG))
                        .cursor_pointer()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.add_assertion(window, cx)),
                        ),
                ),
        );
        for a in &config.assertions {
            let open = self.open_assertion.as_deref() == Some(a.id.as_str());
            let confirming_delete = self.confirm_delete_assertion.as_deref() == Some(a.id.as_str());
            let (id1, id2, id3) = (a.id.clone(), a.id.clone(), a.id.clone());
            let kind_label = ASSERTION_KINDS
                .iter()
                .find(|k| k.0 == a.kind)
                .map(|k| k.1)
                .unwrap_or(a.kind.as_str())
                .to_string();
            let mut card = ui::card(&p)
                .when(open, |d| {
                    d.border_color(p.accent.mix(p.line, 45.0).to_hsla())
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            Switch::new(SharedString::from(format!("a-on-{}", a.id)))
                                .small()
                                .checked(a.enabled)
                                .accessibility_label(format!(
                                    "{} {}",
                                    if a.enabled { "Disable" } else { "Enable" },
                                    a.name
                                ))
                                .tooltip(if a.enabled {
                                    "Disable assertion"
                                } else {
                                    "Enable assertion"
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, c: &bool, _, cx| {
                                    if let Some(a) = this.config.as_mut().and_then(|cfg| {
                                        cfg.assertions.iter_mut().find(|a| a.id == id1)
                                    }) {
                                        a.enabled = *c;
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("a-{}", a.id)))
                                .flex_1()
                                .min_w(px(0.0))
                                .px(px(space::XS))
                                .py(px(space::XXS))
                                .rounded(px(radii::BADGE))
                                .hover(|s| s.bg(p.hover.to_hsla()))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .gap(px(space::MD))
                                .child(div().flex_none().child(ui::icon(
                                    if open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    },
                                    13.0,
                                    p.muted,
                                )))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .truncate()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if a.enabled {
                                                    p.text.to_hsla()
                                                } else {
                                                    p.muted.to_hsla()
                                                })
                                                .child(a.name.clone()),
                                        )
                                        .child(
                                            ui::muted(assertion_subtitle(a, &kind_label), &p)
                                                .min_w(px(0.0))
                                                .truncate(),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.commit_assertion(cx);
                                    let next = (this.open_assertion.as_deref()
                                        != Some(id2.as_str()))
                                    .then(|| id2.clone());
                                    this.open_assertion_editor(next, window, cx);
                                })),
                        )
                        .child(if confirming_delete {
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(space::XS))
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "a-del-confirm-{}",
                                        a.id
                                    )))
                                    .label("Delete?")
                                    .small()
                                    .danger()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some(c) = this.config.as_mut() {
                                            c.assertions.retain(|a| a.id != id3);
                                        }
                                        if this.open_assertion.as_deref() == Some(id3.as_str()) {
                                            this.open_assertion = None;
                                        }
                                        this.confirm_delete_assertion = None;
                                        cx.notify();
                                    })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "a-del-cancel-{}",
                                        a.id
                                    )))
                                    .label("Cancel")
                                    .small()
                                    .ghost()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_delete_assertion = None;
                                        cx.notify();
                                    })),
                                )
                                .into_any_element()
                        } else {
                            Button::new(SharedString::from(format!("a-del-{}", a.id)))
                                .label("Delete")
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.confirm_delete_assertion = Some(id3.clone());
                                    cx.notify();
                                }))
                                .into_any_element()
                        }),
                );
            if open {
                let mut kinds = div().flex().flex_wrap().gap(px(space::XS));
                for (key, label) in ASSERTION_KINDS {
                    let id = a.id.clone();
                    kinds = kinds.child(
                        Button::new(SharedString::from(format!("a-kind-{key}")))
                            .label(label)
                            .small()
                            .selected(a.kind == key)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(a) = this
                                    .config
                                    .as_mut()
                                    .and_then(|c| c.assertions.iter_mut().find(|a| a.id == id))
                                {
                                    a.kind = key.into();
                                }
                                cx.notify();
                            })),
                    );
                }
                let mut sources = div().flex().gap(px(space::XS));
                for (key, label) in [
                    ("response", "Response"),
                    ("request", "Request"),
                    ("event", "SSE event"),
                ] {
                    let id = a.id.clone();
                    sources = sources.child(
                        Button::new(SharedString::from(format!("a-src-{key}")))
                            .label(label)
                            .small()
                            .selected(a.source == key)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(a) = this
                                    .config
                                    .as_mut()
                                    .and_then(|c| c.assertions.iter_mut().find(|a| a.id == id))
                                {
                                    a.source = key.into();
                                }
                                cx.notify();
                            })),
                    );
                }
                let is_required_field = a.kind == "required-field";
                let needs_event = matches!(a.kind.as_str(), "first-data" | "terminal-event");
                let needs_timeout = a.kind == "first-data";
                let mut fields = vec![
                    ui::field("Name", Input::new(&self.a_name), &p).into_any_element(),
                    ui::field("URL pattern", Input::new(&self.a_pattern), &p).into_any_element(),
                    ui::field("Method", Input::new(&self.a_method), &p).into_any_element(),
                ];
                if is_required_field {
                    fields.push(
                        ui::field(
                            "JSONPath",
                            div()
                                .flex()
                                .gap(px(space::SM))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .child(Input::new(&self.a_path)),
                                )
                                .child(
                                    Button::new("a-pick")
                                        .label("Pick from capture")
                                        .small()
                                        .selected(self.path_picker == Some(PickTarget::Assertion))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.path_picker = if this.path_picker
                                                == Some(PickTarget::Assertion)
                                            {
                                                None
                                            } else {
                                                Some(PickTarget::Assertion)
                                            };
                                            cx.notify();
                                        })),
                                ),
                            &p,
                        )
                        .into_any_element(),
                    );
                }
                if needs_event {
                    fields.push(
                        ui::field("Event name", Input::new(&self.a_event), &p).into_any_element(),
                    );
                }
                if needs_timeout {
                    fields.push(
                        ui::field("Timeout (ms)", Input::new(&self.a_timeout), &p)
                            .into_any_element(),
                    );
                }
                let editor = div()
                    .flex()
                    .flex_col()
                    .gap(px(space::MD))
                    .pt(px(space::MD))
                    .child(ui::divider(&p))
                    .child(ui::field("Check", kinds, &p))
                    .when(is_required_field, |d| {
                        d.child(ui::field("Source", sources, &p))
                    })
                    .child(ui::grid(fields))
                    .when(
                        is_required_field && self.path_picker == Some(PickTarget::Assertion),
                        |d| d.child(self.render_path_picker(&a.source, PickTarget::Assertion, cx)),
                    )
                    .child(
                        div().child(
                            Button::new("a-done")
                                .primary()
                                .label("Done")
                                .small()
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.commit_assertion(cx);
                                    this.open_assertion = None;
                                    this.path_picker = None;
                                    cx.notify();
                                })),
                        ),
                    );
                card = card.child(fade_slide_down(
                    editor,
                    SharedString::from(format!("assert-editor-{}", a.id)),
                    motion::MENU_SLIDE_PX,
                    motion::CONTENT_SWAP_MS,
                ));
            }
            col = col.child(card);
        }
        if config.assertions.is_empty() {
            col = col.child(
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
                    .child(ui::icon(IconName::CircleCheck, 24.0, p.muted))
                    .child(
                        div()
                            .text_size(px(typography::CONFIRM_TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("No assertions configured"),
                    )
                    .child(ui::muted(
                        "Automatically check required JSON fields, SSE first-event timing, terminal events, or duplicate IDs.",
                        &p,
                    ))
                    .child(
                        div().pt(px(space::XS)).child(
                            Button::new("assert-empty-add")
                                .primary()
                                .icon(IconName::Plus)
                                .label("Add assertion")
                                .px(px(space::LG))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_assertion(window, cx)
                                })),
                        ),
                    ),
            );
        }
        // Results matrix: every capture with at least one evaluated assertion.
        let mut results = div()
            .flex()
            .flex_col()
            .gap(px(space::XXS))
            .child(ui::h3("Results", &p));
        let evaluated: Vec<(String, String, String, (u32, u32, u32, u32))> = crate::store(cx)
            .read(cx)
            .snapshot
            .records
            .iter()
            .filter_map(|r| {
                let s = r.assertion_summary.as_ref()?;
                let counts = (
                    s.pass as u32,
                    s.fail as u32,
                    s.pending as u32,
                    s.unknown as u32,
                );
                (counts.0 + counts.1 + counts.2 + counts.3 > 0)
                    .then(|| (r.id.clone(), r.method.clone(), short_path(&r.url), counts))
            })
            .take(40)
            .collect();
        if evaluated.is_empty() {
            results = results.child(tool_empty(
                IconName::CircleCheck,
                "No evaluated captures yet",
                &p,
            ));
        }
        for (id, method, path, (ok, bad, wait, unk)) in evaluated {
            results = results.child(
                div()
                    .id(SharedString::from(format!("ares-{id}")))
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .px(px(space::SM))
                    .py(px(space::XS))
                    .rounded(px(radii::BADGE))
                    .text_size(px(typography::H3))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover.to_hsla()))
                    .child(
                        div()
                            .flex_none()
                            .w(px(40.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(p.method_color(&method).to_hsla())
                            .child(SharedString::from(method)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .child(SharedString::from(path)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(if ok > 0 {
                                p.assertion_pass.to_hsla()
                            } else {
                                p.muted.to_hsla()
                            })
                            .child(SharedString::from(format!("{ok} ✓"))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(if bad > 0 {
                                p.danger.to_hsla()
                            } else {
                                p.muted.to_hsla()
                            })
                            .child(SharedString::from(format!("{bad} ✗"))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(p.muted.to_hsla())
                            .child(SharedString::from(format!("{wait} … · {unk} ?"))),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.focus_record(id.clone(), cx))),
            );
        }
        col = col.child(results);
        col.into_any_element()
    }

    // --- repeat ---------------------------------------------------------------------

    fn render_repeat(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let target_id = self
            .repeat_id
            .clone()
            .or_else(|| crate::store(cx).read(cx).selection.focused_id.clone());
        let selected = target_id.as_deref().and_then(|id| {
            crate::store(cx)
                .read(cx)
                .row_by_id(id)
                .map(|r| format!("{} {}", r.method, r.url))
        });
        let running = self
            .jobs
            .iter()
            .any(|j| j.get("state").and_then(Value::as_str) == Some("running"));
        let start_disabled = selected.is_none() || self.busy;
        let count = ui::value_of(&self.repeat_count, cx)
            .trim()
            .parse::<u32>()
            .unwrap_or(5)
            .clamp(1, 1000);
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .min_w(px(0.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .p(px(space::MD))
                    .rounded(px(radii::CALLOUT))
                    .border_1()
                    .border_color(p.q_warn.mix(p.line, 45.0).to_hsla())
                    .bg(p.q_warn.mix(p.bg, 10.0).to_hsla())
                    .text_size(px(typography::TOOLBAR_LABEL))
                    .child(ui::icon(IconName::TriangleAlert, 14.0, p.q_warn))
                    .child("Contacts the upstream server repeatedly and can change server state."),
            )
            .child(ui::field(
                "Request",
                div()
                    .truncate()
                    .text_color(if selected.is_some() {
                        p.text.to_hsla()
                    } else {
                        p.muted.to_hsla()
                    })
                    .child(SharedString::from(selected.clone().unwrap_or_else(|| {
                        "Pick a capture below or select one in the main window.".into()
                    }))),
                &p,
            ))
            .child(self.render_capture_picker("rpick", target_id, Self::set_repeat_target, cx))
            .child(ui::grid(vec![
                ui::field("Count", Input::new(&self.repeat_count), &p).into_any_element(),
                ui::field(
                    "Interval after completion (ms)",
                    Input::new(&self.repeat_interval),
                    &p,
                )
                .into_any_element(),
                ui::field("Timeout (ms)", Input::new(&self.repeat_timeout), &p).into_any_element(),
            ]))
            .child(
                Checkbox::new("repeat-stop")
                    .label("Stop on error")
                    .checked(self.stop_on_error)
                    .cursor_pointer()
                    .on_click(cx.listener(|this, c: &bool, _, cx| {
                        this.stop_on_error = *c;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("repeat-start")
                    .primary()
                    .w_full()
                    .label(format!(
                        "Start {count} request{}",
                        if count == 1 { "" } else { "s" }
                    ))
                    .disabled(start_disabled)
                    .when(!start_disabled, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(record) = this.record_value(this.repeat_id.clone(), cx) else {
                            return;
                        };
                        let num = |s: &Entity<InputState>, d: u32| {
                            ui::value_of(s, cx).trim().parse().unwrap_or(d)
                        };
                        let config = repeat_config(
                            &record,
                            num(&this.repeat_count, 5).clamp(1, 1000),
                            num(&this.repeat_interval, 1000),
                            num(&this.repeat_timeout, 30000),
                            this.stop_on_error,
                        );
                        this.busy = true;
                        ui::spawn_bridge(
                            cx,
                            move |b| b.repeat_start(config),
                            |this: &mut Self, r, cx| {
                                this.busy = false;
                                match r {
                                    Ok(_) => this.refresh_jobs(cx),
                                    Err(e) => this.error = e,
                                }
                            },
                        );
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .pt(px(space::XS))
                    .child(ui::strong("Recent jobs"))
                    .when(running, |d| d.child(ui::chip("Running", p.running_ink, &p)))
                    .child(div().flex_1())
                    .child(
                        Button::new("repeat-refresh")
                            .label("Refresh")
                            .small()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| this.refresh_jobs(cx))),
                    ),
            );
        if self.jobs.is_empty() {
            col = col.child(tool_empty(IconName::Repeat, "No repeat jobs run yet", &p));
        }
        for job in self.jobs.clone() {
            let id = job
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let state = job
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let count = job.get("count").and_then(Value::as_u64).unwrap_or(0);
            let results = job
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let ok = results
                .iter()
                .filter(|r| {
                    r.get("statusCode")
                        .and_then(Value::as_u64)
                        .is_some_and(|s| s < 400)
                })
                .count();
            let done = results.len();
            let label = format!(
                "{} {}",
                job.get("method").and_then(Value::as_str).unwrap_or(""),
                job.get("url").and_then(Value::as_str).unwrap_or("")
            );
            let progress = if count > 0 {
                done as f32 / count as f32
            } else {
                0.0
            };
            let state_tone = match state.as_str() {
                "running" => p.running_ink,
                "completed" | "done" => p.q_ok,
                "failed" | "error" => p.danger,
                _ => p.muted,
            };
            let job_id = id.clone();
            col = col.child(
                ui::card(&p)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(label)),
                            )
                            .child(ui::muted(format!("{done}/{count} · {ok} ok"), &p))
                            .when(!state.is_empty(), |d| {
                                d.child(ui::pill(state.clone(), state_tone, &p))
                            })
                            .when(state == "running", |d| {
                                d.child(
                                    Button::new(SharedString::from(format!("job-cancel-{id}")))
                                        .label("Cancel")
                                        .small()
                                        .danger()
                                        .outline()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            let id = job_id.clone();
                                            ui::spawn_bridge(
                                                cx,
                                                move |b| b.repeat_cancel(id),
                                                |this: &mut Self, _, cx| this.refresh_jobs(cx),
                                            );
                                        })),
                                )
                            }),
                    )
                    .child(
                        div()
                            .h(px(4.0))
                            .w_full()
                            .rounded(px(2.0))
                            .bg(p.raised.to_hsla())
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui_kit::relative(progress.clamp(0.0, 1.0)))
                                    .rounded(px(2.0))
                                    .bg(p.accent.to_hsla()),
                            ),
                    )
                    .when_some(
                        job.get("error").and_then(Value::as_str).map(str::to_string),
                        |d, e| d.child(ui::error_text(e, &p)),
                    ),
            );
        }
        col.into_any_element()
    }

    // --- saved filters ----------------------------------------------------------------

    fn render_views(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass…", &p).into_any_element();
        };
        let has_name = !ui::value_of(&self.view_name, cx).trim().is_empty();
        let active_summary = describe_filters(&crate::store(cx).read(cx).filters);
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .px(px(space::MD))
                    .py(px(space::SM))
                    .rounded(px(radii::CARD))
                    .border_1()
                    .border_color(p.line_subtle.to_hsla())
                    .bg(p.panel.to_hsla())
                    .child(ui::muted("Active table filter", &p))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(typography::TOOLBAR_LABEL))
                            .text_color(p.text.to_hsla())
                            .child(SharedString::from(active_summary)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(space::MD))
                    .child(div().flex_1().min_w(px(0.0)).child(ui::field(
                        "Filter name",
                        Input::new(&self.view_name),
                        &p,
                    )))
                    .child(
                        Button::new("view-save")
                            .label("Save current filters")
                            .px(px(space::LG))
                            .when(has_name, |b| b.primary())
                            .disabled(self.busy || !has_name)
                            .when(!self.busy && has_name, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_current_view(window, cx)
                            })),
                    ),
            );
        if config.views.is_empty() {
            col = col.child(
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
                    .child(ui::icon(IconName::Bookmark, 24.0, p.muted))
                    .child(
                        div()
                            .text_size(px(typography::CONFIRM_TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("No saved filters yet"),
                    )
                    .child(ui::muted(
                        "Name your current traffic filters above to reuse them in one click or from the command palette.",
                        &p,
                    )),
            );
        }
        for view in &config.views {
            let renaming = self.renaming.as_deref() == Some(view.id.as_str());
            let (v1, id2, id3, id4) = (
                view.clone(),
                view.id.clone(),
                view.id.clone(),
                view.id.clone(),
            );
            let (name_rename, name_del) = (view.name.clone(), view.name.clone());
            let mut row = div().flex().items_center().gap(px(space::MD));
            row = if renaming {
                row.child(div().flex_1().child(Input::new(&self.rename).small()))
                    .child(
                        Button::new(SharedString::from(format!("view-rename-save-{}", view.id)))
                            .label("Save")
                            .small()
                            .primary()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let name = ui::value_of(&this.rename, cx).trim().to_string();
                                if let Some(v) = this
                                    .config
                                    .as_mut()
                                    .and_then(|c| c.views.iter_mut().find(|v| v.id == id2))
                                    && !name.is_empty()
                                {
                                    v.name = name;
                                }
                                this.renaming = None;
                                this.save_config(cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!(
                            "view-rename-cancel-{}",
                            view.id
                        )))
                        .label("Cancel")
                        .small()
                        .ghost()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.renaming = None;
                            cx.notify();
                        })),
                    )
            } else {
                row.child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(space::XXS))
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(view.name.clone()),
                        )
                        .child(
                            ui::muted(describe_saved_view(view), &p)
                                .min_w(px(0.0))
                                .truncate(),
                        ),
                )
                .child(
                    Button::new(SharedString::from(format!("v-apply-{}", view.id)))
                        .label("Apply")
                        .small()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let view = v1.clone();
                            let store = crate::store(cx);
                            store.update(cx, |s, cx| {
                                apply_view(&mut s.filters, &view);
                                cx.emit(crate::state::StoreEvent::Changed);
                                cx.notify();
                            });
                            this.notice = format!("Applied {}.", view.name);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("v-rename-{}", view.id)))
                        .label("Rename")
                        .small()
                        .ghost()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.renaming = Some(id3.clone());
                            ui::set_input(&this.rename, name_rename.clone(), window, cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("v-del-{}", view.id)))
                        .label("Delete")
                        .small()
                        .ghost()
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, window, cx| {
                            let id = id4.clone();
                            let name = name_del.clone();
                            let answer = window.prompt(
                                PromptLevel::Warning,
                                &format!("Delete saved filter “{name}”?"),
                                Some("This removes the saved filter preset. Current table filters are unchanged."),
                                &["Delete", "Cancel"],
                                cx,
                            );
                            cx.spawn(async move |this, cx| {
                                if answer.await == Ok(0) {
                                    let _ = this.update(cx, |this, cx| {
                                        if let Some(c) = this.config.as_mut() {
                                            c.views.retain(|v| v.id != id);
                                        }
                                        this.save_config(cx);
                                    });
                                }
                            })
                            .detach();
                        })),
                )
            };
            col = col.child(ui::card(&p).child(row));
        }
        col.into_any_element()
    }

    // --- notes -----------------------------------------------------------------------

    fn render_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let query = ui::value_of(&self.notes_query, cx);
        let filtering = !query.trim().is_empty();
        let target_id = self
            .note_id
            .clone()
            .or_else(|| crate::store(cx).read(cx).selection.focused_id.clone());
        if self.note_hydrated_id != target_id {
            let note = target_id
                .as_deref()
                .and_then(|id| {
                    crate::store(cx)
                        .read(cx)
                        .row_by_id(id)
                        .and_then(|r| r.annotation.as_ref())
                        .map(|a| a.note.clone())
                })
                .unwrap_or_default();
            self.note_text
                .update(cx, |s, cx| s.set_value(note, window, cx));
            self.note_hydrated_id = target_id.clone();
        }
        let (selected, noted): (
            Option<(String, String, CaptureAnnotation)>,
            Vec<(String, String, CaptureAnnotation)>,
        ) = {
            let store = crate::store(cx).read(cx);
            let selected = target_id
                .as_deref()
                .and_then(|id| store.row_by_id(id))
                .map(|r| {
                    (
                        r.id.clone(),
                        format!("{} {}", r.method, r.url),
                        r.annotation.clone().unwrap_or_default(),
                    )
                });
            let noted = store
                .snapshot
                .records
                .iter()
                .filter_map(|r| {
                    r.annotation
                        .clone()
                        .filter(|a| !a.note.is_empty() || !a.color.is_empty())
                        .map(|a| (r.id.clone(), format!("{} {}", r.method, r.url), a))
                })
                .filter(|(_, url, a)| ui::matches_list_search(&query, &[url, &a.note]))
                .collect();
            (selected, noted)
        };
        let mut col = div().flex().flex_col().gap(px(space::MD)).min_w(px(0.0));
        col = col.child(ui::field(
            "Capture",
            self.render_capture_picker("npick", target_id.clone(), Self::set_note_target, cx),
            &p,
        ));
        if let Some((id, label, annotation)) = selected {
            let mut colors = div().flex().items_center().gap(px(space::SM));
            for color in NOTE_COLORS {
                let swatch = RowHighlight::parse(color)
                    .map(|h| p.highlight_color(h))
                    .unwrap_or(p.raised);
                let (id, current) = (id.clone(), annotation.color.clone());
                let is_active = current == color;
                let border_hover = p.text_secondary.to_hsla();
                colors = colors.child(
                    div()
                        .id(SharedString::from(format!(
                            "note-color-{}",
                            if color.is_empty() { "none" } else { color }
                        )))
                        .size(px(22.0))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_2()
                        .border_color(if is_active {
                            p.accent.to_hsla()
                        } else {
                            p.line.to_hsla()
                        })
                        .bg(if color.is_empty() {
                            p.input.to_hsla()
                        } else {
                            swatch.with_alpha(255).mix(p.bg, 60.0).to_hsla()
                        })
                        .hover(move |s| {
                            if is_active {
                                s
                            } else {
                                s.border_color(border_hover)
                            }
                        })
                        .tooltip_text(color_label(color))
                        .cursor_pointer()
                        .when(color.is_empty(), |d| {
                            d.child(ui::icon(IconName::X, 11.0, p.muted))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let note = this.note_text.read(cx).value().to_string();
                            let annotation = CaptureAnnotation {
                                note,
                                color: color.into(),
                            };
                            let id = id.clone();
                            ui::spawn_bridge(
                                cx,
                                move |b| b.annotate_record(id, annotation),
                                |this: &mut Self, r, _| {
                                    if let Err(e) = r {
                                        this.error = e;
                                    }
                                },
                            );
                        })),
                );
            }
            let id_save = id.clone();
            let color_now = annotation.color.clone();
            col = col.child(
                ui::card(&p)
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(label)),
                    )
                    .child(ui::field(
                        "Note",
                        Textarea::new(&self.note_text).h(px(72.0)),
                        &p,
                    ))
                    .child(ui::field("Highlight", colors, &p))
                    .child(
                        Button::new("note-save")
                            .primary()
                            .w_full()
                            .label("Save note and highlight")
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let annotation = CaptureAnnotation {
                                    note: this.note_text.read(cx).value().to_string(),
                                    color: color_now.clone(),
                                };
                                let id = id_save.clone();
                                ui::spawn_bridge(
                                    cx,
                                    move |b| b.annotate_record(id, annotation),
                                    |this: &mut Self, r, _| match r {
                                        Ok(()) => this.notice = "Note saved.".into(),
                                        Err(e) => this.error = e,
                                    },
                                );
                            })),
                    ),
            );
        } else {
            col = col.child(tool_empty(
                IconName::StickyNote,
                "Pick a capture above or select a request in the main window to add a note",
                &p,
            ));
        }
        col = col
            .child(ui::h3("Notes", &p))
            .child(Input::new(&self.notes_query));
        if noted.is_empty() {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(space::SM))
                    .py(px(space::XL))
                    .child(ui::icon(
                        if filtering {
                            IconName::Search
                        } else {
                            IconName::StickyNote
                        },
                        18.0,
                        p.muted,
                    ))
                    .child(ui::muted(
                        if filtering {
                            format!("No notes matching “{}”", query.trim())
                        } else {
                            "No notes yet".to_string()
                        },
                        &p,
                    ))
                    .when(filtering, |d| {
                        d.child(
                            Button::new("notes-clear-search")
                                .small()
                                .label("Clear search")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    ui::set_input(&this.notes_query, "", window, cx);
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        for (id, label, a) in noted {
            let swatch = RowHighlight::parse(&a.color)
                .map(|h| p.highlight_color(h).with_alpha(255))
                .unwrap_or(p.line);
            let is_editing = target_id.as_deref() == Some(id.as_str());
            col = col.child(
                div()
                    .id(SharedString::from(format!("note-{id}")))
                    .flex()
                    .gap(px(space::MD))
                    .items_center()
                    .p(px(space::SM))
                    .rounded(px(radii::CARD))
                    .when(is_editing, |d| {
                        d.bg(p.selection.to_hsla())
                            .text_color(p.selection_text.to_hsla())
                            .hover(|s| s.bg(p.selection_hover.to_hsla()))
                    })
                    .when(!is_editing, |d| d.hover(|s| s.bg(p.hover.to_hsla())))
                    .cursor_pointer()
                    .child(
                        div()
                            .flex_none()
                            .w(px(4.0))
                            .h(px(28.0))
                            .rounded(px(2.0))
                            .bg(swatch.to_hsla()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .child(div().truncate().child(SharedString::from(label)))
                            .child(ui::muted(a.note.clone(), &p).min_w(px(0.0)).truncate()),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_note_target(id.clone(), window, cx);
                        this.focus_record(id.clone(), cx);
                    })),
            );
        }
        col.into_any_element()
    }
}

fn non_empty(value: String, fallback: &str) -> String {
    let v = value.trim();
    if v.is_empty() {
        fallback.to_string()
    } else {
        v.to_string()
    }
}

/// Ask for a destination with the native save panel and write the bytes.
pub fn save_payload(suggested_name: String, bytes: Vec<u8>, cx: &mut gpui_kit::App) {
    let directory = dirs_downloads();
    let receiver = cx.prompt_for_new_path(&directory, Some(&suggested_name));
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(path))) = receiver.await else {
            return;
        };
        let result = cx
            .background_executor()
            .spawn(async move { std::fs::write(&path, bytes).map(|_| path) })
            .await;
        cx.update(|cx| {
            let store = crate::store(cx);
            store.update(cx, |s, cx| {
                let message = match result {
                    Ok(path) => format!(
                        "Saved {}",
                        path.file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_default()
                    ),
                    Err(e) => format!("Could not save: {e}"),
                };
                s.push_toast(crate::bridge::Toast::new(message), None);
                cx.notify();
            });
        });
    })
    .detach();
}

fn dirs_downloads() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join("Downloads"))
        .unwrap_or_else(std::env::temp_dir)
}

impl Render for DailyToolsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let body = match self.tool {
            ToolId::Sessions => self.render_sessions(cx),
            ToolId::Journeys => self.render_journeys(window, cx),
            ToolId::CustomFields => self.render_fields(cx),
            ToolId::Assertions => self.render_assertions(cx),
            ToolId::Repeat => self.render_repeat(cx),
            ToolId::SavedFilters => self.render_views(cx),
            _ => self.render_notes(window, cx),
        };
        let config_tool = matches!(
            self.tool,
            ToolId::Journeys | ToolId::CustomFields | ToolId::Assertions
        );
        let dirty = self.is_dirty();
        let action_disabled = self.busy || !dirty;
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
            .when(!self.error.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .p(px(space::MD))
                        .rounded(px(radii::CALLOUT))
                        .border_1()
                        .border_color(p.danger.mix(p.line, 45.0).to_hsla())
                        .bg(p.danger.mix(p.bg, 10.0).to_hsla())
                        .text_size(px(typography::TOOLBAR_LABEL))
                        .child(ui::icon(IconName::CircleAlert, 14.0, p.danger))
                        .child(div().flex_1().min_w(px(0.0)).child(self.error.clone()))
                        .child(
                            Button::new("daily-err-dismiss")
                                .icon(IconName::X)
                                .small()
                                .ghost()
                                .tooltip("Dismiss")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.error.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(!self.notice.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .p(px(space::MD))
                        .rounded(px(radii::CALLOUT))
                        .border_1()
                        .border_color(p.q_ok.mix(p.line, 45.0).to_hsla())
                        .bg(p.q_ok.mix(p.bg, 10.0).to_hsla())
                        .text_size(px(typography::TOOLBAR_LABEL))
                        .child(ui::icon(IconName::CircleCheck, 14.0, p.q_ok))
                        .child(div().flex_1().min_w(px(0.0)).child(self.notice.clone()))
                        .child(
                            Button::new("daily-notice-dismiss")
                                .icon(IconName::X)
                                .small()
                                .ghost()
                                .tooltip("Dismiss")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.notice.clear();
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(body)
            .when(config_tool, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .pt(px(space::MD))
                        .border_t_1()
                        .border_color(p.line_subtle.to_hsla())
                        .child(
                            Button::new("daily-save")
                                .primary()
                                .px(px(space::LG))
                                .label(if self.busy {
                                    "Saving…"
                                } else {
                                    "Save preferences"
                                })
                                .disabled(action_disabled)
                                .when(!action_disabled, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_delete_field = None;
                                    this.confirm_delete_assertion = None;
                                    this.commit_assertion(cx);
                                    this.save_config(cx);
                                })),
                        )
                        .child(
                            Button::new("daily-reload")
                                .px(px(space::LG))
                                .label("Reload")
                                .disabled(self.busy)
                                .when(!self.busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    // Discard the draft and read the saved preferences again.
                                    this.open_field = None;
                                    this.open_assertion = None;
                                    this.confirm_delete_field = None;
                                    this.confirm_delete_assertion = None;
                                    this.path_picker = None;
                                    this.error.clear();
                                    this.notice.clear();
                                    this.reload(window, cx);
                                    cx.notify();
                                })),
                        )
                        .when(dirty, |d| {
                            d.child(ui::pill("Unsaved changes", p.q_warn, &p))
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_path_supports_wildcards_and_indexes() {
        let v = json!({"data": {"items": [{"id": 1}, {"id": 2}], "meta": {"a": 1, "b": 2}}});
        assert_eq!(
            json_path_values(&v, "$.data.items[*].id"),
            vec![json!(1), json!(2)]
        );
        assert_eq!(json_path_values(&v, "$.data.items[1].id"), vec![json!(2)]);
        assert_eq!(json_path_values(&v, "$.data.meta.*").len(), 2);
        assert!(json_path_values(&v, "$.nope").is_empty());
    }

    #[test]
    fn previews_body_event_and_header_locations() {
        let record = json!({
            "request": {"headers": [["X-Request-Id", "r1"]], "body": "{\"q\":\"x\"}"},
            "response": {"headers": [], "body": "{\"id\":7}"},
            "events": [{"data": "{\"id\":1}"}, {"data": "not json"}, {"data": "{\"id\":2}"}]
        });
        let loc = |source: &str, path: &str| FieldLocation {
            pattern: "*".into(),
            method: "*".into(),
            source: source.into(),
            path: path.into(),
        };
        assert_eq!(
            preview_location(&record, &loc("response", "$.id")),
            vec!["7"]
        );
        assert_eq!(preview_location(&record, &loc("request", "$.q")), vec!["x"]);
        assert_eq!(
            preview_location(&record, &loc("event", "$.id")),
            vec!["1", "2"]
        );
        assert_eq!(
            preview_location(&record, &loc("requestHeader", "x-request-id")),
            vec!["r1"]
        );
    }

    #[test]
    fn script_limit_and_summary() {
        assert!(script_within_limit(FIELD_SCRIPT_TEMPLATE));
        assert!(!script_within_limit(&"x".repeat(FIELD_SCRIPT_LIMIT + 1)));
        let field = CustomFieldConfig {
            id: "f".into(),
            name: "Order".into(),
            locations: vec![FieldLocation {
                pattern: "*".into(),
                method: "*".into(),
                source: "response".into(),
                path: "$.id".into(),
            }],
            script: Some(FIELD_SCRIPT_TEMPLATE.into()),
        };
        assert_eq!(field_summary(&field), "Script · response $.id");
    }

    #[test]
    fn saved_view_round_trips_filters() {
        let mut filters = TrafficFilters::default();
        filters.search.text = "orders".into();
        filters.search.scope = SearchScope::Response;
        filters.quick.protocols = vec![Protocol::Sse];
        filters.quick.statuses = vec![4, 5];
        filters.device = Some("10.0.0.2".into());
        filters.library = Library::Pinned;
        let view = view_from_filters("v1".into(), "Errors".into(), &filters);
        let mut applied = TrafficFilters::default();
        apply_view(&mut applied, &view);
        assert_eq!(applied.search.text, "orders");
        assert_eq!(applied.search.scope, SearchScope::Response);
        assert_eq!(applied.quick.protocols, vec![Protocol::Sse]);
        assert_eq!(applied.quick.statuses, vec![4, 5]);
        assert_eq!(applied.device.as_deref(), Some("10.0.0.2"));
        assert_eq!(applied.library, Library::Pinned);
        assert_eq!(applied.applied_view_id.as_deref(), Some("v1"));
    }

    #[test]
    fn repeat_config_falls_back_to_record_url() {
        let record = json!({"url": "https://a.example/x", "method": "POST", "request": {"headers": [["a", "b"]], "bodyBase64": "e30="}});
        let config = repeat_config(&record, 3, 100, 1000, true);
        assert_eq!(config["request"]["url"], "https://a.example/x");
        assert_eq!(config["request"]["method"], "POST");
        assert_eq!(config["count"], 3);
        assert_eq!(config["confirmSend"], true);
    }

    #[test]
    fn flattening_lists_leaves_with_wildcard_arrays() {
        let doc = json!({"context": {"searchId": "abc"}, "items": [{"id": 1}, {"id": 2}], "empty": null, "odd key": true});
        let leaves = flatten_json_paths(&doc, 20);
        assert!(leaves.contains(&("$.context.searchId".to_string(), "abc".to_string())));
        assert!(leaves.contains(&("$.items[*].id".to_string(), "1".to_string())));
        assert!(leaves.contains(&("$['odd key']".to_string(), "true".to_string())));
        assert!(!leaves.iter().any(|(p, _)| p == "$.empty"));
        assert_eq!(flatten_json_paths(&doc, 1).len(), 1);
    }

    #[test]
    fn key_detection_ranks_ids_shared_by_captures() {
        let record = |search: &str| {
            json!({
                "request": {"headers": [["X-Request-Id", "r1"], ["accept", "*/*"]], "body": ""},
                "response": {"headers": [], "body": format!("{{\"context\":{{\"searchId\":\"{search}\"}},\"price\":1}}")},
                "events": []
            })
        };
        let found = detect_correlation_keys(&[record("a"), record("b")]);
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .any(|k| k.kind == "path" && k.key == "$.context.searchId" && k.count == 2)
        );
        assert!(
            found
                .iter()
                .any(|k| k.kind == "header" && k.key == "x-request-id" && k.count == 2)
        );
        assert!(
            detect_correlation_keys(&[json!({"response": {"body": "{\"price\":1}"}})]).is_empty()
        );
    }

    #[test]
    fn filter_summary_and_short_paths() {
        assert_eq!(describe_filters(&TrafficFilters::default()), "any content");
        let mut filters = TrafficFilters::default();
        filters.search.text = "orders".into();
        filters.quick.statuses = vec![4];
        filters.library = Library::Pinned;
        assert_eq!(describe_filters(&filters), "“orders” · 4xx · pinned");
        assert_eq!(
            short_path("https://api.example.com/v1/search?q=1"),
            "/v1/search?q=1"
        );
        assert_eq!(short_path("https://api.example.com"), "/");
    }

    #[test]
    fn move_item_reorders() {
        let mut v = vec![1, 2, 3];
        assert!(move_item(&mut v, 0, 2));
        assert_eq!(v, vec![2, 3, 1]);
        assert!(!move_item(&mut v, 0, 0) && !move_item(&mut v, 5, 0));
    }
}
