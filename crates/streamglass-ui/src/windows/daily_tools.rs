//! Tools ▸ Daily work (`DailyTools.tsx`, `daily-tools.mjs`, `custom-fields.mjs`, spec §3.E):
//! Sessions, Journeys, Custom Fields, Assertions, Repeat, Saved filters and Notes.
//!
//! Productivity configuration (journey keys, custom fields, assertions, saved filters) is a
//! draft of [`ProductivityConfig`] saved with `save_productivity(config, expected_revision)`;
//! the engine validates JSONPath, the 16384-character field-script limit and stale revisions.
//! Sessions, repeat jobs and notes act on the engine directly.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{
    Editor, EditorState, InputEvent, InputState, Textarea, TextareaState,
};
use gpui_kit::component::list::ListState;
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _, Size};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseDownEvent, ParentElement as _,
    PathPromptOptions, Pixels, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, anchored, canvas, deferred, div,
};

use serde_json::{Value, json};
use streamglass_core::{
    AssertionConfig, CaptureAnnotation, CaptureSessionMeta, CustomFieldConfig, FieldLocation,
    ProductivityConfig, SavedFilter, SearchCondition,
};

use super::compare_diff::path_segments;
use super::tools_window::{tool_empty, tool_empty_card};
use super::ui;
use crate::bridge::ToolId;
use crate::components::TooltipText as _;
use crate::components::confirm_in_window;
use crate::components::dropdown::{
    METHOD_ANY_LABEL, MethodListDelegate, SelectOption, method_input, method_list_state,
    method_value_from_label, select_field, select_state,
};
use crate::components::editor_support;
use crate::components::motion::{fade_in, rotating_chevron};
use crate::components::text_field;
use crate::state::{
    ContentType, Joiner, Library, MatchMode, Protocol, SearchScope, TrafficFilters,
};
use crate::theme::{BannerTone, RowHighlight, metrics, motion, radii, space, typography};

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

/// Which capture dropdown is being synced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapturePick {
    Preview,
    Repeat,
    Note,
}

type CaptureSelectSig = (Vec<(String, Option<u16>)>, Option<String>, bool);

/// Engine-matching range validation for numeric Daily Tools fields.
#[must_use]
pub fn validate_u32_range(raw: &str, min: u32, max: u32) -> Result<u32, String> {
    match raw.trim().parse::<u32>() {
        Ok(v) if (min..=max).contains(&v) => Ok(v),
        _ => Err(format!("Enter a number from {min} to {max}.")),
    }
}

/// Format a capture row for searchable capture dropdowns.
#[must_use]
pub fn capture_dropdown_label(method: &str, status: Option<u16>, url: &str) -> SharedString {
    match status {
        Some(code) => format!("{method} {code} {}", short_path(url)).into(),
        None => format!("{method} {}", short_path(url)).into(),
    }
}

/// Shorten a correlation id to 12 chars with an ellipsis when truncated.
#[must_use]
pub fn short_correlation_id(id: &str) -> String {
    let mut chars = id.chars();
    let head: String = chars.by_ref().take(12).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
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
    if !s.any_conditions() {
        s.clear_results();
    }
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
    source_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    path: Entity<InputState>,
    pattern: Entity<InputState>,
    method: Entity<InputState>,
    method_list: Entity<ListState<MethodListDelegate>>,
    _sub: Subscription,
}

pub struct DailyToolsPanel {
    tool: ToolId,
    config: Option<ProductivityConfig>,
    baseline: Option<ProductivityConfig>,
    revision: u64,
    external_footer: bool,
    hydrating: bool,
    busy: bool,
    error: String,
    notice: String,
    // sessions
    sessions: Vec<CaptureSessionMeta>,
    session_name: Entity<InputState>,
    browsing: Option<(String, String, Vec<Value>)>,
    browsing_loading: Option<String>,
    // journeys
    journey_paths: Entity<EditorState>,
    journey_headers: Entity<EditorState>,
    journey_inventory: Entity<InputState>,
    journey_hydrated: bool,
    journey_value: Entity<InputState>,
    journeys: Vec<JourneyView>,
    uncorrelated: Vec<JourneyRow>,
    journeys_loading: bool,
    detecting_keys: bool,
    updated_at: String,
    settings_open: bool,
    uncorrelated_open: bool,
    suggestions: Option<Vec<KeySuggestion>>,
    suggestion_source: String,
    copied_journey_id: Option<String>,
    filtered_journey_id: Option<String>,
    // shared capture dropdowns (Custom Fields preview, Repeat, Notes)
    pick_errors: bool,
    preview_id: Option<String>,
    repeat_id: Option<String>,
    note_id: Option<String>,
    note_hydrated_id: Option<String>,
    note_loaded_text: String,
    note_dirty: bool,
    preview_capture_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    repeat_capture_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    note_capture_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    preview_capture_sig: Option<CaptureSelectSig>,
    repeat_capture_sig: Option<CaptureSelectSig>,
    note_capture_sig: Option<CaptureSelectSig>,
    // floating JSON path picker
    path_picker: Option<PickTarget>,
    path_search: Entity<InputState>,
    // fields
    open_field: Option<String>,
    creating_field: bool,
    field_name: Entity<InputState>,
    field_locations: Vec<LocationRow>,
    field_script: Entity<EditorState>,
    field_script_on: bool,
    // assertions
    open_assertion: Option<String>,
    creating_assertion: bool,
    a_kind: String,
    a_kind_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    a_source: String,
    a_name: Entity<InputState>,
    a_pattern: Entity<InputState>,
    a_method: Entity<InputState>,
    a_method_list: Entity<ListState<MethodListDelegate>>,
    a_path: Entity<InputState>,
    a_event: Entity<InputState>,
    a_timeout: Entity<InputState>,
    a_timeout_error: Option<String>,
    // repeat
    repeat_count: Entity<InputState>,
    repeat_interval: Entity<InputState>,
    repeat_timeout: Entity<InputState>,
    repeat_error: Option<String>,
    stop_on_error: bool,
    jobs: Vec<Value>,
    repeat_poll_task: Option<Task<()>>,
    // saved filters
    view_name: Entity<InputState>,
    renaming: Option<String>,
    rename: Entity<InputState>,
    applied_view_id: Option<String>,
    // notes
    notes_query: Entity<InputState>,
    note_text: Entity<TextareaState>,
    path_picker_scroll: ScrollHandle,
    /// Bounds of the "Pick from capture" button that opened the picker.
    path_picker_trigger: Rc<Cell<Option<Bounds<Pixels>>>>,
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
        let path_search = ui::input(window, cx, "Search paths or values", "");
        let path_search_sub = cx.subscribe(&path_search, |_: &mut Self, _, _: &InputEvent, cx| {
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
        let repeat_interval = ui::input(window, cx, "1000", "1000");
        let repeat_timeout = ui::input(window, cx, "30000", "30000");
        let repeat_count_sub =
            cx.subscribe(&repeat_count, |this: &mut Self, _, _: &InputEvent, cx| {
                this.validate_repeat_inputs(cx);
                cx.notify();
            });
        let repeat_interval_sub = cx.subscribe(
            &repeat_interval,
            |this: &mut Self, _, _: &InputEvent, cx| {
                this.validate_repeat_inputs(cx);
                cx.notify();
            },
        );
        let repeat_timeout_sub =
            cx.subscribe(&repeat_timeout, |this: &mut Self, _, _: &InputEvent, cx| {
                this.validate_repeat_inputs(cx);
                cx.notify();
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
        let preview_capture_state = select_state(Vec::new(), None, true, window, cx);
        let repeat_capture_state = select_state(Vec::new(), None, true, window, cx);
        let note_capture_state = select_state(Vec::new(), None, true, window, cx);
        let preview_cap_sub = cx.subscribe_in(
            &preview_capture_state,
            window,
            |this: &mut Self, _, event: &SelectEvent<SearchableVec<SelectOption>>, window, cx| {
                if this.hydrating {
                    return;
                }
                if let SelectEvent::Confirm(Some(id)) = event {
                    this.set_preview(id.clone(), window, cx);
                }
            },
        );
        let repeat_cap_sub = cx.subscribe_in(
            &repeat_capture_state,
            window,
            |this: &mut Self, _, event: &SelectEvent<SearchableVec<SelectOption>>, window, cx| {
                if this.hydrating {
                    return;
                }
                if let SelectEvent::Confirm(Some(id)) = event {
                    this.set_repeat_target(id.clone(), window, cx);
                }
            },
        );
        let note_cap_sub = cx.subscribe_in(
            &note_capture_state,
            window,
            |this: &mut Self, _, event: &SelectEvent<SearchableVec<SelectOption>>, window, cx| {
                if this.hydrating {
                    return;
                }
                if let SelectEvent::Confirm(Some(id)) = event {
                    this.set_note_target(id.clone(), window, cx);
                }
            },
        );
        let a_kind_options: Vec<SelectOption> = ASSERTION_KINDS
            .iter()
            .map(|(k, l)| SelectOption::new(*l, *k))
            .collect();
        let a_kind_state = select_state(a_kind_options, None, false, window, cx);
        let a_kind_sub = cx.subscribe_in(
            &a_kind_state,
            window,
            |this: &mut Self, _, event: &SelectEvent<SearchableVec<SelectOption>>, _, cx| {
                if this.hydrating {
                    return;
                }
                if let SelectEvent::Confirm(Some(kind)) = event {
                    this.a_kind = kind.clone();
                    if let Some(id) = this.open_assertion.as_deref()
                        && let Some(a) = this
                            .config
                            .as_mut()
                            .and_then(|c| c.assertions.iter_mut().find(|a| a.id == id))
                    {
                        a.kind = kind.clone();
                    }
                    this.a_timeout_error = None;
                    cx.notify();
                }
            },
        );
        let a_method = ui::input(window, cx, METHOD_ANY_LABEL, "");
        let a_method_list = method_list_state(&a_method, window, cx);
        let a_timeout = ui::input(window, cx, "5000", "5000");
        let a_timeout_sub = cx.subscribe(&a_timeout, |this: &mut Self, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.a_timeout_error =
                    validate_u32_range(&ui::value_of(&this.a_timeout, cx), 1, 3_600_000).err();
                cx.notify();
            }
        });
        let note_text = cx.new(|cx| TextareaState::new(window, cx).rows(3).placeholder("Note"));
        let note_text_sub = cx.subscribe(&note_text, |this: &mut Self, _, e: &InputEvent, cx| {
            if matches!(e, InputEvent::Change) {
                this.note_dirty =
                    this.note_text.read(cx).value().as_ref() != this.note_loaded_text.as_str();
                cx.notify();
            }
        });
        let store_sub = cx.observe(&crate::store(cx), |_: &mut Self, _, cx| cx.notify());
        let mut this = Self {
            tool,
            config: None,
            baseline: None,
            revision: 0,
            external_footer: false,
            hydrating: false,
            busy: false,
            error: String::new(),
            notice: String::new(),
            sessions: Vec::new(),
            session_name,
            browsing: None,
            browsing_loading: None,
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
            journeys_loading: false,
            detecting_keys: false,
            updated_at: String::new(),
            settings_open: false,
            uncorrelated_open: false,
            suggestions: None,
            suggestion_source: String::new(),
            copied_journey_id: None,
            filtered_journey_id: None,
            pick_errors: false,
            preview_id: None,
            repeat_id: None,
            note_id: None,
            note_hydrated_id: None,
            note_loaded_text: String::new(),
            note_dirty: false,
            preview_capture_state,
            repeat_capture_state,
            note_capture_state,
            preview_capture_sig: None,
            repeat_capture_sig: None,
            note_capture_sig: None,
            path_picker: None,
            path_search,
            open_field: None,
            creating_field: false,
            field_name: ui::input(window, cx, "Field name", ""),
            field_locations: Vec::new(),
            field_script: cx.new(|cx| {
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
            }),
            field_script_on: false,
            open_assertion: None,
            creating_assertion: false,
            a_kind: "required-field".into(),
            a_kind_state,
            a_source: "response".into(),
            a_name: ui::input(window, cx, "Name", ""),
            a_pattern: ui::input(window, cx, "*", ""),
            a_method,
            a_method_list,
            a_path: ui::input(window, cx, "$.data.id", ""),
            a_event: ui::input(window, cx, "Event name", ""),
            a_timeout,
            a_timeout_error: None,
            repeat_count,
            repeat_interval,
            repeat_timeout,
            repeat_error: None,
            stop_on_error: true,
            jobs: Vec::new(),
            repeat_poll_task: None,
            view_name,
            renaming: None,
            rename: ui::input(window, cx, "New name", ""),
            applied_view_id: None,
            notes_query,
            note_text,
            path_picker_scroll: ScrollHandle::new(),
            path_picker_trigger: Rc::new(Cell::new(None)),
            parent_scroll: None,
            _subscriptions: vec![
                rerender,
                path_search_sub,
                session_sub,
                journey_val_sub,
                repeat_count_sub,
                repeat_interval_sub,
                repeat_timeout_sub,
                view_name_sub,
                preview_cap_sub,
                repeat_cap_sub,
                note_cap_sub,
                a_kind_sub,
                a_timeout_sub,
                note_text_sub,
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

    /// Tell the panel that `ToolsWindow` renders [`Self::render_footer`] outside the scroll area.
    pub fn set_external_footer(&mut self, external: bool) {
        self.external_footer = external;
    }

    pub fn set_tool(&mut self, tool: ToolId, cx: &mut Context<Self>) {
        self.tool = tool;
        self.error.clear();
        self.notice.clear();
        self.path_picker = None;
        if tool == ToolId::Repeat {
            self.refresh_jobs(cx);
        } else {
            self.repeat_poll_task = None;
        }
        if tool == ToolId::Sessions {
            self.refresh_sessions(cx);
        }
        if tool == ToolId::Journeys {
            self.refresh_journeys(cx);
        }
        cx.notify();
    }

    fn has_running_job(&self) -> bool {
        self.jobs
            .iter()
            .any(|j| j.get("state").and_then(Value::as_str) == Some("running"))
    }

    fn ensure_repeat_polling(&mut self, cx: &mut Context<Self>) {
        if self.tool != ToolId::Repeat || !self.has_running_job() {
            self.repeat_poll_task = None;
            return;
        }
        if self.repeat_poll_task.is_some() {
            return;
        }
        let task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let keep = this
                    .update(cx, |this, cx| {
                        if this.tool != ToolId::Repeat || !this.has_running_job() {
                            this.repeat_poll_task = None;
                            return false;
                        }
                        this.refresh_jobs(cx);
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        });
        self.repeat_poll_task = Some(task);
    }

    fn validate_repeat_inputs(&mut self, cx: &App) {
        self.repeat_error = validate_u32_range(&ui::value_of(&self.repeat_count, cx), 1, 1000)
            .err()
            .map(|e| format!("Count: {e}"))
            .or_else(|| {
                validate_u32_range(&ui::value_of(&self.repeat_interval, cx), 0, 300_000)
                    .err()
                    .map(|e| format!("Interval: {e}"))
            })
            .or_else(|| {
                validate_u32_range(&ui::value_of(&self.repeat_timeout, cx), 1, 300_000)
                    .err()
                    .map(|e| format!("Timeout: {e}"))
            });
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
            s.filters.search.text = value.clone();
            cx.emit(crate::state::StoreEvent::Changed);
            cx.notify();
        });
        self.filtered_journey_id = Some(value.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.filtered_journey_id.as_deref() == Some(value.as_str()) {
                    this.filtered_journey_id = None;
                    cx.notify();
                }
            });
        })
        .detach();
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
        (self.config.is_some() && self.config != self.baseline)
            || self.creating_field
            || self.creating_assertion
            || self.note_dirty
    }

    /// Whether a specific daily tool has unsaved changes.
    #[must_use]
    pub fn is_tool_dirty(&self, tool: ToolId) -> bool {
        match (self.config.as_ref(), self.baseline.as_ref(), tool) {
            (Some(c), Some(b), ToolId::Journeys) => c.journey != b.journey,
            (Some(c), Some(b), ToolId::CustomFields) => c.fields != b.fields || self.creating_field,
            (Some(c), Some(b), ToolId::Assertions) => {
                c.assertions != b.assertions || self.creating_assertion
            }
            (_, _, ToolId::Notes) => self.note_dirty,
            _ => false,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.busy
    }

    pub(super) fn has_unsaved_note(&self) -> bool {
        self.note_dirty
    }

    /// Edits typed in an open field or assertion editor that are not in the draft config yet.
    fn open_editor_tool(&self, cx: &App) -> Option<ToolId> {
        let config = self.config.as_ref()?;
        let field_changed = self.creating_field
            || self.editor_field(cx).is_some_and(|edited| {
                config
                    .fields
                    .iter()
                    .any(|f| f.id == edited.id && *f != edited)
            });
        if field_changed {
            return Some(ToolId::CustomFields);
        }
        let assertion_changed = self.creating_assertion
            || self.editor_assertion(cx).is_some_and(|edited| {
                config
                    .assertions
                    .iter()
                    .any(|a| a.id == edited.id && *a != edited)
            });
        assertion_changed.then_some(ToolId::Assertions)
    }

    /// The first tool whose journey, field or assertion settings are unsaved.
    pub(super) fn unsaved_config_tool(&self, cx: &App) -> Option<ToolId> {
        [ToolId::Journeys, ToolId::CustomFields, ToolId::Assertions]
            .into_iter()
            .find(|t| self.is_tool_dirty(*t))
            .or_else(|| self.open_editor_tool(cx))
            .or_else(|| {
                (self.config.is_some() && self.config != self.baseline).then_some(ToolId::Journeys)
            })
    }

    /// Save journeys, fields and assertions before the window closes, including an editor that is
    /// still open. Returns `false` when an invalid value blocks saving.
    pub(super) fn save_config_on_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.a_timeout_error.is_some() && self.a_kind == "first-data" {
            return false;
        }
        self.commit_field(cx);
        self.commit_assertion(cx);
        self.open_assertion = None;
        self.creating_assertion = false;
        self.path_picker = None;
        self.save_config(cx);
        true
    }

    /// Save the unsaved note before the window closes, keeping the capture's highlight.
    pub(super) fn save_note_on_close(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.note_hydrated_id.clone() else {
            return false;
        };
        let color = crate::store(cx)
            .read(cx)
            .row_by_id(&id)
            .and_then(|r| r.annotation.as_ref())
            .map(|a| a.color.clone())
            .unwrap_or_default();
        let note = self.note_text.read(cx).value().to_string();
        let annotation = CaptureAnnotation {
            note: note.clone(),
            color,
        };
        self.busy = true;
        self.error.clear();
        ui::spawn_bridge(
            cx,
            move |b| b.annotate_record(id, annotation),
            move |this: &mut Self, r, _| {
                this.busy = false;
                match r {
                    Ok(()) => {
                        this.note_loaded_text = note;
                        this.note_dirty = false;
                    }
                    Err(e) => this.error = e,
                }
            },
        );
        true
    }

    /// Put the open custom-field editor into the draft config and close the editor.
    fn commit_field(&mut self, cx: &mut Context<Self>) {
        if let Some(field) = self.editor_field(cx)
            && let Some(c) = self.config.as_mut()
        {
            if let Some(slot) = c.fields.iter_mut().find(|f| f.id == field.id) {
                *slot = field;
            } else {
                c.fields.push(field);
            }
            self.notice.clear();
        }
        self.open_field = None;
        self.creating_field = false;
        self.path_picker = None;
        cx.notify();
    }

    /// Discard unsaved drafts across Daily Tools.
    pub fn discard_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(baseline) = self.baseline.clone() {
            self.config = Some(baseline);
            self.journey_hydrated = false;
        }
        self.open_field = None;
        self.creating_field = false;
        self.open_assertion = None;
        self.creating_assertion = false;
        self.a_timeout_error = None;
        self.path_picker = None;
        self.note_dirty = false;
        let loaded = self.note_loaded_text.clone();
        self.note_text
            .update(cx, |s, cx| s.set_value(loaded, window, cx));
        self.error.clear();
        self.notice.clear();
        cx.notify();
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
            |this: &mut Self, r, cx| {
                if let Ok(value) = r {
                    this.jobs = value
                        .get("jobs")
                        .and_then(Value::as_array)
                        .cloned()
                        .or_else(|| value.as_array().cloned())
                        .unwrap_or_default();
                }
                this.ensure_repeat_polling(cx);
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
        self.note_loaded_text = note.clone();
        self.note_dirty = false;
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

    fn sync_capture_dropdown(
        &mut self,
        pick: CapturePick,
        selected_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let errors_only = self.pick_errors;
        let (state, sig_slot) = match pick {
            CapturePick::Preview => (
                self.preview_capture_state.clone(),
                self.preview_capture_sig.as_ref(),
            ),
            CapturePick::Repeat => (
                self.repeat_capture_state.clone(),
                self.repeat_capture_sig.as_ref(),
            ),
            CapturePick::Note => (
                self.note_capture_state.clone(),
                self.note_capture_sig.as_ref(),
            ),
        };
        let (sig_rows, options) = {
            let store = crate::store(cx).read(cx);
            let mut sig_rows = Vec::new();
            let mut options = Vec::new();
            for r in store
                .snapshot
                .records
                .iter()
                .filter(|r| r.kind != "tunnel")
                .filter(|r| {
                    !errors_only || r.error.is_some() || r.status_code.is_some_and(|s| s >= 400)
                })
                .take(200)
            {
                sig_rows.push((r.id.clone(), r.status_code));
                options.push(SelectOption::new(
                    capture_dropdown_label(&r.method, r.status_code, &r.url),
                    r.id.clone(),
                ));
            }
            if let Some(ref sel) = selected_id
                && !sig_rows.iter().any(|(id, _)| id == sel)
                && let Some(r) = store.snapshot.records.iter().find(|r| &r.id == sel)
            {
                sig_rows.insert(0, (r.id.clone(), r.status_code));
                options.insert(
                    0,
                    SelectOption::new(
                        capture_dropdown_label(&r.method, r.status_code, &r.url),
                        r.id.clone(),
                    ),
                );
            }
            (sig_rows, options)
        };
        let next_sig = (sig_rows, selected_id.clone(), errors_only);
        if sig_slot == Some(&next_sig) {
            return;
        }
        match pick {
            CapturePick::Preview => self.preview_capture_sig = Some(next_sig),
            CapturePick::Repeat => self.repeat_capture_sig = Some(next_sig),
            CapturePick::Note => self.note_capture_sig = Some(next_sig),
        }
        self.hydrating = true;
        state.update(cx, |s, cx| {
            s.set_items(SearchableVec::new(options), window, cx);
            if let Some(ref id) = selected_id {
                s.set_selected_value(id, window, cx);
            } else {
                s.set_selected_index(None, window, cx);
            }
        });
        self.hydrating = false;
    }

    /// Searchable capture dropdown showing the chosen capture (with Errors filter + Use selected).
    fn render_capture_dropdown(
        &mut self,
        id_prefix: &'static str,
        pick: CapturePick,
        selected: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_capture_dropdown(pick, selected, window, cx);
        let state = match pick {
            CapturePick::Preview => self.preview_capture_state.clone(),
            CapturePick::Repeat => self.repeat_capture_state.clone(),
            CapturePick::Note => self.note_capture_state.clone(),
        };
        let focused = crate::store(cx).read(cx).selection.focused_id.clone();
        let use_selected = focused.clone();
        div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .min_w(px(0.0))
            .child(
                div().flex_1().min_w(px(0.0)).child(
                    select_field(
                        SharedString::from(format!("{id_prefix}-select")),
                        &state,
                        "Pick a capture",
                        None,
                        &ui::palette(cx),
                    )
                    .with_size(Size::Medium)
                    .accessibility_label("Capture"),
                ),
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
                            match pick {
                                CapturePick::Preview => this.set_preview(id, window, cx),
                                CapturePick::Repeat => this.set_repeat_target(id, window, cx),
                                CapturePick::Note => this.set_note_target(id, window, cx),
                            }
                        }
                    })),
            )
            .into_any_element()
    }

    /// Records where the open picker's trigger button is.
    fn path_picker_trigger_probe(&self) -> impl IntoElement + use<> {
        let bounds_cell = self.path_picker_trigger.clone();
        canvas(
            move |bounds, _, _| bounds_cell.set(Some(bounds)),
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// Floating ~420px searchable JSONPath/header picker with no nested capture list.
    fn render_path_picker(
        &self,
        source: &str,
        target: PickTarget,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let search = ui::value_of(&self.path_search, cx);
        let active_id = self
            .preview_id
            .clone()
            .or_else(|| crate::store(cx).read(cx).selection.focused_id.clone());
        let capture_label = active_id
            .as_deref()
            .and_then(|id| crate::store(cx).read(cx).row_by_id(id))
            .map(|r| format!("{} {}", r.method, short_path(&r.url)))
            .unwrap_or_else(|| "No capture selected".into());
        let record = self.record_value(active_id, cx);
        let all_leaves: Vec<(String, String)> = match record {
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
                    .map(|doc| flatten_json_paths(&doc, 120))
                    .unwrap_or_default(),
                    "event" => record
                        .get("events")
                        .and_then(Value::as_array)
                        .and_then(|events| {
                            events
                                .iter()
                                .find_map(|e| first_json(e.get("data").and_then(Value::as_str)))
                        })
                        .map(|doc| flatten_json_paths(&doc, 120))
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
        let leaves: Vec<(String, String)> = all_leaves
            .into_iter()
            .filter(|(path, sample)| ui::matches_list_search(&search, &[path, sample]))
            .collect();
        let mut list = div()
            .id("path-picker-list")
            .flex()
            .flex_col()
            .max_h(px(260.0))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.path_picker_scroll);
        if leaves.is_empty() {
            list = list.child(tool_empty(
                IconName::Search,
                if !search.trim().is_empty() {
                    "No matching paths"
                } else {
                    "Nothing to pick in this capture"
                },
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
                            .max_w(px(240.0))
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
            .id(SharedString::from(format!("path-picker-{target:?}")))
            .w(px(420.0))
            .max_h(px(360.0))
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .p(px(space::MD))
            .rounded(px(radii::CARD))
            .border_1()
            .border_color(p.line.to_hsla())
            .bg(p.raised.to_hsla())
            .shadow(crate::components::menu_shadow(p.menu_shadow))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                // The trigger button toggles the picker itself.
                let on_trigger = this
                    .path_picker_trigger
                    .get()
                    .is_some_and(|b| b.contains(&event.position));
                if !on_trigger {
                    this.path_picker = None;
                    cx.notify();
                }
            }))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    this.path_picker = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::SM))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .child(ui::strong("Pick a path"))
                            .child(ui::muted(capture_label, &p).truncate()),
                    )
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
            .child(text_field(&self.path_search, &p).small())
            .child(list);
        deferred(
            anchored()
                .snap_to_window_with_margin(px(8.0))
                .child(fade_in(
                    panel,
                    SharedString::from(format!("path-picker-anim-{target:?}")),
                    motion::FAST_MS,
                )),
        )
        .with_priority(10)
        .into_any_element()
    }

    // --- journeys data ------------------------------------------------------------------

    /// Re-group the most recent captures with the current (draft) correlation keys off-thread.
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
        let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        self.journeys_loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let details: Vec<streamglass_core::CaptureRecord> = ids
                        .into_iter()
                        .filter_map(|id| bridge.get_record_detail(id).ok().flatten())
                        .collect();
                    let refs: Vec<&streamglass_core::CaptureRecord> = details.iter().collect();
                    let by_id: HashMap<&str, &JourneyRow> =
                        rows.iter().map(|r| (r.id.as_str(), r)).collect();
                    let mut journeys: Vec<JourneyView> = Vec::new();
                    let mut correlated: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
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
                            .map(|r| {
                                (r.started_at - started_at) * 1000.0 + r.duration_ms.unwrap_or(0.0)
                            })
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
                    let uncorrelated = rows
                        .iter()
                        .filter(|r| !correlated.contains(&r.id))
                        .take(100)
                        .cloned()
                        .collect();
                    (journeys, uncorrelated)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.journeys = result.0;
                this.uncorrelated = result.1;
                this.journeys_loading = false;
                this.updated_at = chrono::Local::now().format("%H:%M").to_string();
                cx.notify();
            });
        })
        .detach();
    }

    /// `Detect keys`: look for `searchId`-like fields and `x-request-id`-like headers off-thread.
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
        let has_focused = focused.is_some();
        self.detecting_keys = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (source, found) = cx
                .background_executor()
                .spawn(async move {
                    let loaded: Vec<Value> = ids
                        .into_iter()
                        .filter_map(|id| bridge.get_record_detail(id).ok().flatten())
                        .filter_map(|r| serde_json::to_value(r).ok())
                        .collect();
                    let source = if has_focused && loaded.len() <= 1 {
                        "the selected".into()
                    } else {
                        format!("the {} most recent", loaded.len())
                    };
                    let found = detect_correlation_keys(&loaded);
                    (source, found)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.suggestion_source = source;
                this.suggestions = Some(found);
                this.detecting_keys = false;
                cx.notify();
            });
        })
        .detach();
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
                    text_field(&self.session_name, &p),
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
                        .label("Import session")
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
                tool_empty_card(
                    IconName::Archive,
                    "No saved sessions yet",
                    "Archive current captures as a snapshot to browse, export, or compare against live traffic.",
                    None,
                    &p,
                ),
            );
        }
        for meta in self.sessions.clone() {
            let (id1, id2, id3) = (meta.id.clone(), meta.id.clone(), meta.id.clone());
            let (name_browse, name_del) = (meta.name.clone(), meta.name.clone());
            let is_browsing = browsing_id.as_deref() == Some(meta.id.as_str());
            let is_loading = self.browsing_loading.as_deref() == Some(meta.id.as_str());
            let mut session_card = ui::card(&p)
                .when(is_browsing || is_loading, |d| {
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
                                .label(if is_browsing || is_loading {
                                    "Hide"
                                } else {
                                    "Browse"
                                })
                                .small()
                                .selected(is_browsing || is_loading)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if is_browsing || is_loading {
                                        this.browsing = None;
                                        this.browsing_loading = None;
                                        cx.notify();
                                        return;
                                    }
                                    let id = id1.clone();
                                    let session_name = name_browse.clone();
                                    this.browsing = None;
                                    this.browsing_loading = Some(id.clone());
                                    cx.notify();
                                    ui::spawn_bridge(
                                        cx,
                                        move |b| b.sessions_get(id.clone()).map(|v| (id, v)),
                                        move |this: &mut Self, r, _| {
                                            this.browsing_loading = None;
                                            match r {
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
                                            }
                                        },
                                    );
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("s-export-{}", meta.id)))
                                .label("Export")
                                .small()
                                .cursor_pointer()
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    let id = id2.clone();
                                    ui::spawn_bridge(
                                        cx,
                                        move |b| b.sessions_export(id),
                                        |this: &mut Self, r, cx| match r {
                                            Ok(payload) => save_payload(
                                                payload.suggested_name,
                                                payload.bytes,
                                                cx,
                                            ),
                                            Err(e) => {
                                                this.error =
                                                    format!("Could not export session: {e}")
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
                                    let answer = confirm_in_window(
                                        &format!("Delete session “{name}”?"),
                                        Some("The saved archive is permanently removed. Live captures are not affected."),
                                        "Delete",
                                        true,
                                        window,
                                        cx,
                                    );
                                    cx.spawn(async move |this, cx| {
                                        if answer.await {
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
                );
            if is_loading {
                session_card = session_card
                    .child(ui::divider(&p))
                    .child(ui::muted("Loading archive", &p));
            } else if is_browsing && let Some((id, _session_name, records)) = self.browsing.clone()
            {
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
                session_card = session_card.child(ui::divider(&p)).child(fade_in(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(space::XS))
                        .child(ui::muted(
                            format!("{} requests · read-only", records.len()),
                            &p,
                        ))
                        .child(rows_box),
                    SharedString::from(format!("session-browse-{id}")),
                    motion::FAST_MS,
                ));
            }
            col = col.child(session_card);
        }
        col.into_any_element()
    }

    // --- journeys -----------------------------------------------------------

    fn render_journeys(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass", &p).into_any_element();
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
                if self.journeys_loading {
                    "Loading journeys".to_string()
                } else if self.updated_at.is_empty() {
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
                    .disabled(!has_records || self.journeys_loading)
                    .when(has_records && !self.journeys_loading, |b| {
                        b.cursor_pointer()
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_journeys(cx))),
            )
            .child(
                Button::new("journey-detect")
                    .label(if self.detecting_keys {
                        "Detecting"
                    } else {
                        "Detect keys"
                    })
                    .small()
                    .when(self.journeys.is_empty(), |b| b.primary())
                    .disabled(!has_records || self.detecting_keys)
                    .when(has_records && !self.detecting_keys, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _, _, cx| this.detect_keys(cx))),
            );

        let mut settings = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .child(ui::disclosure_header(
                "journey-settings",
                "Correlation settings",
                settings_open,
                &p,
                cx.listener(|this, _, _, cx| {
                    this.settings_open = !this.settings_open;
                    cx.notify();
                }),
            ));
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
                        text_field(&self.journey_inventory, &p),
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
                tool_empty_card(
                    IconName::Route,
                    if no_keys {
                        "No correlation keys configured"
                    } else {
                        "No journeys grouped yet"
                    },
                    "Requests sharing a correlation ID (such as searchId or x-request-id) are grouped into one timeline.",
                    has_records.then(|| {
                        Button::new("journey-empty-detect")
                            .primary()
                            .label("Detect keys from recent traffic")
                            .px(px(space::LG))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| this.detect_keys(cx)))
                            .into_any_element()
                    }),
                    &p,
                ),
            );
        }
        for (j_index, journey) in self.journeys.iter().take(20).enumerate() {
            let short = short_correlation_id(&journey.correlation_id);
            let full_id = journey.correlation_id.clone();
            let copy_id = full_id.clone();
            let filter_id = full_id.clone();
            let copied_this = self.copied_journey_id.as_deref() == Some(full_id.as_str());
            let filtered_this = self.filtered_journey_id.as_deref() == Some(full_id.as_str());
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
                            .tooltip_text(full_id.clone())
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
                            .icon(if copied_this {
                                IconName::Check
                            } else {
                                IconName::Copy
                            })
                            .small()
                            .ghost()
                            .tooltip(if copied_this {
                                "Copied"
                            } else {
                                "Copy correlation ID"
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                ui::copy_text(copy_id.clone(), cx);
                                let id = copy_id.clone();
                                this.copied_journey_id = Some(id.clone());
                                cx.notify();
                                cx.spawn(async move |this, cx| {
                                    cx.background_executor()
                                        .timer(Duration::from_millis(1500))
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        if this.copied_journey_id.as_deref() == Some(id.as_str()) {
                                            this.copied_journey_id = None;
                                            cx.notify();
                                        }
                                    });
                                })
                                .detach();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("jr-filter-{j_index}")))
                            .label(if filtered_this { "Filtered" } else { "Filter" })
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
                        .h(px(24.0))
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
                                .flex_basis(gpui_kit::relative(0.4))
                                .min_w(px(150.0))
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

        let mut uncorrelated =
            div()
                .flex()
                .flex_col()
                .gap(px(space::XS))
                .child(ui::disclosure_header(
                    "journey-uncorrelated",
                    format!("{} uncorrelated", self.uncorrelated.len()),
                    self.uncorrelated_open,
                    &p,
                    cx.listener(|this, _, _, cx| {
                        this.uncorrelated_open = !this.uncorrelated_open;
                        cx.notify();
                    }),
                ));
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
                            .child(text_field(&self.journey_value, &p)),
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

    fn new_location_row(
        loc: &FieldLocation,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> LocationRow {
        let options: Vec<SelectOption> = FIELD_SOURCES
            .iter()
            .map(|(k, l)| SelectOption::new(*l, *k))
            .collect();
        let selected = FIELD_SOURCES
            .iter()
            .position(|(k, _)| *k == loc.source)
            .map(gpui_kit::component::IndexPath::new);
        let source_state = select_state(options, selected, false, window, cx);
        let sub = cx.subscribe_in(
            &source_state,
            window,
            move |this: &mut Self, _, event: &SelectEvent<SearchableVec<SelectOption>>, _, cx| {
                if this.hydrating {
                    return;
                }
                if let SelectEvent::Confirm(Some(source)) = event
                    && let Some(row) = this.field_locations.get_mut(index)
                {
                    row.source = source.clone();
                    cx.notify();
                }
            },
        );
        let method = ui::input(window, cx, METHOD_ANY_LABEL, loc.method.clone());
        let method_list = method_list_state(&method, window, cx);
        LocationRow {
            source: loc.source.clone(),
            source_state,
            path: ui::input(window, cx, "$.data.id", loc.path.clone()),
            pattern: ui::input(window, cx, "*", loc.pattern.clone()),
            method,
            method_list,
            _sub: sub,
        }
    }

    fn start_new_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.path_picker = None;
        self.creating_field = true;
        self.open_field = Some(ui::fresh_id("field"));
        self.field_locations.clear();
        ui::set_input(&self.field_name, "", window, cx);
        let default_loc = FieldLocation {
            pattern: "*".into(),
            method: "*".into(),
            source: "response".into(),
            path: "$.id".into(),
        };
        let row = Self::new_location_row(&default_loc, 0, window, cx);
        self.field_locations.push(row);
        self.field_script_on = false;
        self.field_script.update(cx, |s, cx| {
            s.set_value(FIELD_SCRIPT_TEMPLATE.to_string(), window, cx)
        });
        cx.notify();
    }

    fn open_field_editor(
        &mut self,
        id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.path_picker = None;
        self.creating_field = false;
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
        for (index, loc) in field.locations.iter().enumerate() {
            let row = Self::new_location_row(loc, index, window, cx);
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
        let name = ui::value_of(&self.field_name, cx).trim().to_string();
        Some(CustomFieldConfig {
            id,
            name: if name.is_empty() {
                "Unnamed field".into()
            } else {
                name
            },
            locations: self
                .field_locations
                .iter()
                .map(|l| FieldLocation {
                    pattern: non_empty(ui::value_of(&l.pattern, cx), "*"),
                    method: method_value_from_label(&ui::value_of(&l.method, cx)).to_uppercase(),
                    source: l.source.clone(),
                    path: ui::value_of(&l.path, cx).trim().to_string(),
                })
                .collect(),
            script: (self.field_script_on && !script.trim().is_empty()).then_some(script),
        })
    }

    fn render_fields(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass", &p).into_any_element();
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
                        .when(total == 0 && !self.creating_field, |b| b.primary())
                        .px(px(space::LG))
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.start_new_field(window, cx);
                        })),
                ),
        );
        if self.creating_field {
            let draft_card = ui::card(&p)
                .border_color(p.accent.mix(p.line, 45.0).to_hsla())
                .child(ui::strong("New custom field"))
                .child(self.render_field_editor(cx));
            col = col.child(draft_card);
        }
        if total == 0 && !self.creating_field {
            col = col.child(
                tool_empty_card(
                    IconName::Tags,
                    "No custom fields yet",
                    "Pull IDs, flags, or tokens from request/response bodies and headers into a dedicated column.",
                    Some(
                        Button::new("field-empty-add")
                            .primary()
                            .icon(IconName::Plus)
                            .label("Add custom field")
                            .px(px(space::LG))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_new_field(window, cx);
                            }))
                            .into_any_element(),
                    ),
                    &p,
                ),
            );
        }
        for (index, field) in config.fields.iter().enumerate() {
            let open =
                !self.creating_field && self.open_field.as_deref() == Some(field.id.as_str());
            let (id1, id2, del_name) = (field.id.clone(), field.id.clone(), field.name.clone());
            let first = index == 0;
            let last = index + 1 >= total;
            let chev = rotating_chevron(
                SharedString::from(format!("field-chev-{}", field.id)),
                open,
                metrics::ICON_SM,
                p.muted,
                window,
                cx,
            );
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
                                .child(div().flex_none().child(chev))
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
                                    let next = (this.creating_field
                                        || this.open_field.as_deref() != Some(id1.as_str()))
                                    .then(|| id1.clone());
                                    this.open_field_editor(next, window, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("f-up-{}", field.id)))
                                .icon(IconName::ArrowUp)
                                .small()
                                .ghost()
                                .accessibility_label("Move up")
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
                                .icon(IconName::ArrowDown)
                                .small()
                                .ghost()
                                .accessibility_label("Move down")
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
                        .child(
                            Button::new(SharedString::from(format!("f-del-{}", field.id)))
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .accessibility_label("Delete field")
                                .tooltip("Delete field")
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    let id = id2.clone();
                                    let detail =
                                        format!("Remove “{del_name}”? Changes apply after Save.");
                                    let answer = confirm_in_window(
                                        "Delete custom field?",
                                        Some(&detail),
                                        "Delete",
                                        true,
                                        window,
                                        cx,
                                    );
                                    cx.spawn(async move |this, cx| {
                                        if answer.await {
                                            let _ = this.update(cx, |this, cx| {
                                                if let Some(c) = this.config.as_mut() {
                                                    c.fields.retain(|f| f.id != id);
                                                }
                                                if this.open_field.as_deref() == Some(id.as_str()) {
                                                    this.open_field = None;
                                                    this.creating_field = false;
                                                }
                                                cx.notify();
                                            });
                                        }
                                    })
                                    .detach();
                                })),
                        ),
                );
            if open {
                card = card.child(self.render_field_editor(cx));
            }
            col = col.child(card);
        }
        if total > 0 {
            col = col.child(self.render_fields_preview(&config, window, cx));
        }
        col.into_any_element()
    }

    /// `Preview` (`CustomFieldsSection`): the values every field extracts from a chosen capture.
    fn render_fields_preview(
        &mut self,
        config: &ProductivityConfig,
        window: &mut Window,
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
            .child(self.render_capture_dropdown("fpick", CapturePick::Preview, current, window, cx))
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
            let picker_open = self.path_picker == Some(PickTarget::Location(index));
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
                    .child(ui::grid(vec![
                        ui::field(
                            "Source",
                            select_field(
                                SharedString::from(format!("loc-src-{index}")),
                                &row.source_state,
                                "Source",
                                None,
                                &p,
                            )
                            .with_size(Size::Medium)
                            .accessibility_label("Field source"),
                            &p,
                        )
                        .into_any_element(),
                        ui::field(
                            if row.source.ends_with("Header") {
                                "Header name"
                            } else {
                                "JSONPath"
                            },
                            text_field(&row.path, &p),
                            &p,
                        )
                        .into_any_element(),
                        ui::field("URL pattern", text_field(&row.pattern, &p), &p)
                            .into_any_element(),
                        ui::field(
                            "Method",
                            method_input(&row.method, &row.method_list, &p).with_size(Size::Medium),
                            &p,
                        )
                        .into_any_element(),
                    ]))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .child(
                                div()
                                    .relative()
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "loc-pick-{index}"
                                        )))
                                        .label("Pick from capture")
                                        .small()
                                        .selected(picker_open)
                                        .cursor_pointer()
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                if this.path_picker
                                                    == Some(PickTarget::Location(index))
                                                {
                                                    this.path_picker = None;
                                                } else {
                                                    ui::set_input(
                                                        &this.path_search,
                                                        "",
                                                        window,
                                                        cx,
                                                    );
                                                    this.path_picker_trigger.set(None);
                                                    this.path_picker =
                                                        Some(PickTarget::Location(index));
                                                    this.path_search
                                                        .update(cx, |s, cx| s.focus(window, cx));
                                                }
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .when(picker_open, |d| {
                                        d.child(self.path_picker_trigger_probe()).child(
                                            self.render_path_picker(
                                                &row.source,
                                                PickTarget::Location(index),
                                                cx,
                                            ),
                                        )
                                    }),
                            )
                            .child(div().flex_1())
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
                            ),
                    ),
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
        let is_creating = self.creating_field;
        let editor = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .pt(px(space::MD))
            .child(ui::divider(&p))
            .child(ui::field("Name", text_field(&self.field_name, &p), &p))
            .child(ui::field("Locations", locations, &p))
            .child(div().child(
                Button::new("loc-add")
                    .icon(IconName::Plus)
                    .label("Add location")
                    .small()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, window, cx| {
                        let index = this.field_locations.len();
                        let loc = FieldLocation {
                            source: "response".into(),
                            path: String::new(),
                            pattern: "*".into(),
                            method: "*".into(),
                        };
                        let row = Self::new_location_row(&loc, index, window, cx);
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
                            .label(if is_creating { "Add" } else { "Done" })
                            .disabled(over)
                            .when(!over, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| this.commit_field(cx))),
                    )
                    .child(
                        Button::new("field-cancel")
                            .px(px(space::LG))
                            .label("Cancel")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_field = None;
                                this.creating_field = false;
                                this.path_picker = None;
                                cx.notify();
                            })),
                    ),
            );
        fade_in(
            editor,
            SharedString::from(format!("field-editor-{editor_id}")),
            motion::FAST_MS,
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
        self.path_picker = None;
        self.creating_assertion = false;
        self.a_timeout_error = None;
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
        self.a_kind = a.kind.clone();
        self.a_source = a.source.clone();
        self.hydrating = true;
        let kind = a.kind.clone();
        self.a_kind_state.update(cx, |s, cx| {
            s.set_selected_value(&kind, window, cx);
        });
        self.hydrating = false;
        ui::set_input(&self.a_name, a.name, window, cx);
        ui::set_input(&self.a_pattern, a.pattern, window, cx);
        ui::set_input(&self.a_method, a.method, window, cx);
        ui::set_input(&self.a_path, a.path, window, cx);
        ui::set_input(&self.a_event, a.event_name, window, cx);
        ui::set_input(&self.a_timeout, a.timeout_ms.to_string(), window, cx);
        cx.notify();
    }

    /// The open assertion editor's values, as [`Self::commit_assertion`] would store them.
    fn editor_assertion(&self, cx: &App) -> Option<AssertionConfig> {
        let id = self.open_assertion.clone()?;
        let stored = self
            .config
            .as_ref()?
            .assertions
            .iter()
            .find(|a| a.id == id)?
            .clone();
        let v = |s: &Entity<InputState>| ui::value_of(s, cx);
        let name = v(&self.a_name).trim().to_string();
        Some(AssertionConfig {
            name: if name.is_empty() {
                "Assertion".into()
            } else {
                name
            },
            pattern: non_empty(v(&self.a_pattern), "*"),
            method: method_value_from_label(&v(&self.a_method)).to_uppercase(),
            kind: self.a_kind.clone(),
            path: v(&self.a_path),
            source: self.a_source.clone(),
            event_name: v(&self.a_event),
            timeout_ms: validate_u32_range(&v(&self.a_timeout), 1, 3_600_000)
                .unwrap_or(stored.timeout_ms),
            ..stored
        })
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
        let timeout_ms = match validate_u32_range(&timeout, 1, 3_600_000) {
            Ok(t) => {
                self.a_timeout_error = None;
                Some(t)
            }
            Err(msg) => {
                if self.a_kind == "first-data" {
                    self.a_timeout_error = Some(msg);
                }
                None
            }
        };
        let method = method_value_from_label(&method).to_uppercase();
        let name = if name.trim().is_empty() {
            "Assertion".into()
        } else {
            name.trim().to_string()
        };
        if let Some(c) = self.config.as_mut() {
            if let Some(a) = c.assertions.iter_mut().find(|a| a.id == id) {
                a.name = name;
                a.pattern = non_empty(pattern, "*");
                a.method = method;
                a.kind = self.a_kind.clone();
                a.source = self.a_source.clone();
                a.path = path;
                a.event_name = event;
                if let Some(t) = timeout_ms {
                    a.timeout_ms = t;
                }
            } else if self.creating_assertion {
                c.assertions.push(AssertionConfig {
                    id,
                    name,
                    enabled: true,
                    pattern: non_empty(pattern, "*"),
                    method,
                    kind: self.a_kind.clone(),
                    path,
                    source: self.a_source.clone(),
                    event_name: event,
                    timeout_ms: timeout_ms.unwrap_or(5000),
                });
                self.creating_assertion = false;
            }
        }
    }

    fn add_assertion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.path_picker = None;
        self.creating_assertion = true;
        self.a_timeout_error = None;
        self.open_assertion = Some(ui::fresh_id("check"));
        self.a_kind = "required-field".into();
        self.a_source = "response".into();
        self.hydrating = true;
        self.a_kind_state.update(cx, |s, cx| {
            s.set_selected_value(&"required-field".to_string(), window, cx);
        });
        self.hydrating = false;
        ui::set_input(&self.a_name, "", window, cx);
        ui::set_input(&self.a_pattern, "*", window, cx);
        ui::set_input(&self.a_method, "*", window, cx);
        ui::set_input(&self.a_path, "$.id", window, cx);
        ui::set_input(&self.a_event, "", window, cx);
        ui::set_input(&self.a_timeout, "5000", window, cx);
        cx.notify();
    }

    fn render_assertion_editor_body(
        &mut self,
        editor_id: String,
        is_creating: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let mut sources = div().flex().gap(px(space::XS));
        for (key, label) in [
            ("response", "Response"),
            ("request", "Request"),
            ("event", "SSE event"),
        ] {
            sources = sources.child(
                Button::new(SharedString::from(format!("a-src-{key}")))
                    .label(label)
                    .small()
                    .selected(self.a_source == key)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.a_source = key.into();
                        if let Some(id) = this.open_assertion.as_deref()
                            && let Some(a) = this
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
        let is_required_field = self.a_kind == "required-field";
        let needs_event = matches!(self.a_kind.as_str(), "first-data" | "terminal-event");
        let needs_timeout = self.a_kind == "first-data";
        let picker_open = self.path_picker == Some(PickTarget::Assertion);
        let mut fields = vec![
            ui::field("Name", text_field(&self.a_name, &p), &p).into_any_element(),
            ui::field("URL pattern", text_field(&self.a_pattern, &p), &p).into_any_element(),
            ui::field(
                "Method",
                method_input(&self.a_method, &self.a_method_list, &p).with_size(Size::Medium),
                &p,
            )
            .into_any_element(),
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
                                .child(text_field(&self.a_path, &p)),
                        )
                        .child(
                            div()
                                .relative()
                                .child(
                                    Button::new("a-pick")
                                        .label("Pick from capture")
                                        .small()
                                        .selected(picker_open)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            if this.path_picker == Some(PickTarget::Assertion) {
                                                this.path_picker = None;
                                            } else {
                                                ui::set_input(&this.path_search, "", window, cx);
                                                this.path_picker_trigger.set(None);
                                                this.path_picker = Some(PickTarget::Assertion);
                                                this.path_search
                                                    .update(cx, |s, cx| s.focus(window, cx));
                                            }
                                            cx.notify();
                                        })),
                                )
                                .when(picker_open, |d| {
                                    d.child(self.path_picker_trigger_probe()).child(
                                        self.render_path_picker(
                                            &self.a_source,
                                            PickTarget::Assertion,
                                            cx,
                                        ),
                                    )
                                }),
                        ),
                    &p,
                )
                .into_any_element(),
            );
        }
        if needs_event {
            fields.push(
                ui::field("Event name", text_field(&self.a_event, &p), &p).into_any_element(),
            );
        }
        if needs_timeout {
            let mut input = text_field(&self.a_timeout, &p);
            if self.a_timeout_error.is_some() {
                input = input.border_color(p.danger.to_hsla());
            }
            fields.push(
                ui::field(
                    "Timeout (ms)",
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(space::XXS))
                        .child(input)
                        .when_some(self.a_timeout_error.as_ref(), |d, msg| {
                            d.child(ui::error_text(msg.clone(), &p))
                        }),
                    &p,
                )
                .into_any_element(),
            );
        }
        let done_disabled = needs_timeout && self.a_timeout_error.is_some();
        let editor = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .pt(px(space::MD))
            .child(ui::divider(&p))
            .child(ui::field(
                "Type",
                select_field(
                    "a-kind-select",
                    &self.a_kind_state,
                    "Assertion type",
                    Some(260.0),
                    &p,
                )
                .with_size(Size::Medium)
                .accessibility_label("Assertion type"),
                &p,
            ))
            .when(is_required_field, |d| {
                d.child(ui::field("Source", sources, &p))
            })
            .child(ui::grid(fields))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .child(
                        Button::new("a-done")
                            .primary()
                            .px(px(space::LG))
                            .label(if is_creating { "Add" } else { "Done" })
                            .disabled(done_disabled)
                            .when(!done_disabled, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.commit_assertion(cx);
                                this.open_assertion = None;
                                this.creating_assertion = false;
                                this.path_picker = None;
                                this.notice.clear();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("a-cancel")
                            .px(px(space::LG))
                            .label("Cancel")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_assertion = None;
                                this.creating_assertion = false;
                                this.a_timeout_error = None;
                                this.path_picker = None;
                                cx.notify();
                            })),
                    ),
            );
        fade_in(
            editor,
            SharedString::from(format!("assert-editor-{editor_id}")),
            motion::FAST_MS,
        )
        .into_any_element()
    }

    fn render_assertions(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let Some(config) = self.config.clone() else {
            return ui::muted("Connecting to Streamglass", &p).into_any_element();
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
                        .when(total == 0 && !self.creating_assertion, |b| b.primary())
                        .px(px(space::LG))
                        .cursor_pointer()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.add_assertion(window, cx)),
                        ),
                ),
        );
        if self.creating_assertion {
            let draft_id = self.open_assertion.clone().unwrap_or_default();
            let draft_card = ui::card(&p)
                .border_color(p.accent.mix(p.line, 45.0).to_hsla())
                .child(ui::strong("New assertion"))
                .child(self.render_assertion_editor_body(draft_id, true, cx));
            col = col.child(draft_card);
        }
        for a in &config.assertions {
            let open =
                !self.creating_assertion && self.open_assertion.as_deref() == Some(a.id.as_str());
            let (id1, id2, id3, del_name) =
                (a.id.clone(), a.id.clone(), a.id.clone(), a.name.clone());
            let kind_label = ASSERTION_KINDS
                .iter()
                .find(|k| k.0 == a.kind)
                .map(|k| k.1)
                .unwrap_or(a.kind.as_str())
                .to_string();
            let chev = rotating_chevron(
                SharedString::from(format!("assert-chev-{}", a.id)),
                open,
                metrics::ICON_SM,
                p.muted,
                window,
                cx,
            );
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
                                .child(div().flex_none().child(chev))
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
                                    if !this.creating_assertion {
                                        this.commit_assertion(cx);
                                    }
                                    let next = (this.creating_assertion
                                        || this.open_assertion.as_deref() != Some(id2.as_str()))
                                    .then(|| id2.clone());
                                    this.open_assertion_editor(next, window, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("a-del-{}", a.id)))
                                .icon(IconName::Trash)
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .accessibility_label("Delete assertion")
                                .tooltip("Delete assertion")
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    let id = id3.clone();
                                    let detail =
                                        format!("Remove “{del_name}”? Changes apply after Save.");
                                    let answer = confirm_in_window(
                                        "Delete assertion?",
                                        Some(&detail),
                                        "Delete",
                                        true,
                                        window,
                                        cx,
                                    );
                                    cx.spawn(async move |this, cx| {
                                        if answer.await {
                                            let _ = this.update(cx, |this, cx| {
                                                if let Some(c) = this.config.as_mut() {
                                                    c.assertions.retain(|a| a.id != id);
                                                }
                                                if this.open_assertion.as_deref()
                                                    == Some(id.as_str())
                                                {
                                                    this.open_assertion = None;
                                                    this.creating_assertion = false;
                                                }
                                                cx.notify();
                                            });
                                        }
                                    })
                                    .detach();
                                })),
                        ),
                );
            if open {
                card = card.child(self.render_assertion_editor_body(a.id.clone(), false, cx));
            }
            col = col.child(card);
        }
        if config.assertions.is_empty() && !self.creating_assertion {
            col = col.child(
                tool_empty_card(
                    IconName::CircleCheck,
                    "No assertions configured",
                    "Automatically check required JSON fields, SSE first-event timing, terminal events, or duplicate IDs.",
                    Some(
                        Button::new("assert-empty-add")
                            .primary()
                            .icon(IconName::Plus)
                            .label("Add assertion")
                            .px(px(space::LG))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_assertion(window, cx)
                            }))
                            .into_any_element(),
                    ),
                    &p,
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
                            .child(SharedString::from(format!("{wait} ○ · {unk} ?"))),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.focus_record(id.clone(), cx))),
            );
        }
        col = col.child(results);
        col.into_any_element()
    }

    // --- repeat ---------------------------------------------------------------------

    fn render_repeat(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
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
        let running = self.has_running_job();
        let start_disabled = selected.is_none() || self.busy || self.repeat_error.is_some();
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
                "Capture",
                self.render_capture_dropdown("rpick", CapturePick::Repeat, target_id, window, cx),
                &p,
            ))
            .child(ui::grid(vec![
                ui::field("Count", text_field(&self.repeat_count, &p), &p).into_any_element(),
                ui::field(
                    "Interval after completion (ms)",
                    text_field(&self.repeat_interval, &p),
                    &p,
                )
                .into_any_element(),
                ui::field("Timeout (ms)", text_field(&self.repeat_timeout, &p), &p)
                    .into_any_element(),
            ]))
            .when_some(self.repeat_error.as_ref(), |d, err| {
                d.child(ui::error_text(err.clone(), &p))
            })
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
                        this.validate_repeat_inputs(cx);
                        if this.repeat_error.is_some() {
                            cx.notify();
                            return;
                        }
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
            return ui::muted("Connecting to Streamglass", &p).into_any_element();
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
                        text_field(&self.view_name, &p),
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
                tool_empty_card(
                    IconName::Bookmark,
                    "No saved filters yet",
                    "Name your current traffic filters above to reuse them in one click or from the command palette.",
                    None,
                    &p,
                ),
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
                row.child(div().flex_1().child(text_field(&self.rename, &p).small()))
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
                        .label(if self.applied_view_id.as_deref() == Some(view.id.as_str()) {
                            "Applied"
                        } else {
                            "Apply"
                        })
                        .small()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let view = v1.clone();
                            let applied_id = view.id.clone();
                            let store = crate::store(cx);
                            store.update(cx, |s, cx| {
                                apply_view(&mut s.filters, &view);
                                cx.emit(crate::state::StoreEvent::Changed);
                                cx.notify();
                            });
                            this.applied_view_id = Some(applied_id.clone());
                            cx.notify();
                            cx.spawn(async move |this, cx| {
                                cx.background_executor()
                                    .timer(Duration::from_millis(1500))
                                    .await;
                                let _ = this.update(cx, |this, cx| {
                                    if this.applied_view_id.as_deref() == Some(applied_id.as_str())
                                    {
                                        this.applied_view_id = None;
                                        cx.notify();
                                    }
                                });
                            })
                            .detach();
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
                            let answer = confirm_in_window(
                                &format!("Delete saved filter “{name}”?"),
                                Some("This removes the saved filter preset. Current table filters are unchanged."),
                                "Delete",
                                true,
                                window,
                                cx,
                            );
                            cx.spawn(async move |this, cx| {
                                if answer.await {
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
        let focused_id = crate::store(cx).read(cx).selection.focused_id.clone();
        // Keep the current target pinned while the user has unsaved note edits so clicking
        // another row in the main window cannot overwrite the typed draft.
        let target_id = if self.note_dirty && self.note_hydrated_id.is_some() {
            self.note_hydrated_id.clone()
        } else {
            self.note_id.clone().or_else(|| focused_id.clone())
        };
        if !self.note_dirty && self.note_hydrated_id != target_id {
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
            self.note_loaded_text = note.clone();
            self.note_dirty = false;
            self.note_text
                .update(cx, |s, cx| s.set_value(note, window, cx));
            self.note_hydrated_id = target_id.clone();
        }
        let main_selection_moved =
            self.note_dirty && focused_id.is_some() && focused_id != target_id;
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
            self.render_capture_dropdown("npick", CapturePick::Note, target_id.clone(), window, cx),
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
                                note: note.clone(),
                                color: color.into(),
                            };
                            let id = id.clone();
                            ui::spawn_bridge(
                                cx,
                                move |b| b.annotate_record(id, annotation),
                                move |this: &mut Self, r, _| match r {
                                    Ok(()) => {
                                        this.note_loaded_text = note;
                                        this.note_dirty = false;
                                    }
                                    Err(e) => this.error = e,
                                },
                            );
                        })),
                );
            }
            let id_save = id.clone();
            let color_now = annotation.color.clone();
            let switch_id = focused_id.clone();
            col = col.child(
                ui::card(&p)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(label)),
                            )
                            .when(self.note_dirty, |d| {
                                d.child(ui::pill("Unsaved note", p.q_warn, &p))
                            })
                            .when(main_selection_moved, |d| {
                                d.child(
                                    Button::new("note-switch-selected")
                                        .label("Discard & switch")
                                        .small()
                                        .ghost()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if let Some(next) = switch_id.clone() {
                                                this.set_note_target(next, window, cx);
                                            }
                                        })),
                                )
                            }),
                    )
                    .child(ui::field(
                        "Note",
                        Textarea::new(&self.note_text)
                            .bg(p.input.to_hsla())
                            .h(px(72.0)),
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
                                let saved_note = this.note_text.read(cx).value().to_string();
                                let annotation = CaptureAnnotation {
                                    note: saved_note.clone(),
                                    color: color_now.clone(),
                                };
                                let id = id_save.clone();
                                ui::spawn_bridge(
                                    cx,
                                    move |b| b.annotate_record(id, annotation),
                                    move |this: &mut Self, r, _| match r {
                                        Ok(()) => {
                                            this.note_loaded_text = saved_note;
                                            this.note_dirty = false;
                                            this.notice = "Note saved.".into();
                                        }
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
            .child(text_field(&self.notes_query, &p));
        if noted.is_empty() {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(space::SM))
                    .text_center()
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

impl DailyToolsPanel {
    /// Optional pinned footer controls for `ToolsWindow` (outside the scrolling body).
    pub fn render_footer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(
            self.tool,
            ToolId::Journeys | ToolId::CustomFields | ToolId::Assertions
        ) {
            return None;
        }
        let p = ui::palette(cx);
        let dirty = self.is_dirty();
        let save_disabled = self.busy || !dirty;
        Some(
            div()
                .flex()
                .flex_1()
                .min_w(px(0.0))
                .items_center()
                .gap(px(space::MD))
                .child(
                    Button::new("daily-save")
                        .primary()
                        .px(px(space::LG))
                        .label(if self.busy { "Saving" } else { "Save" })
                        .tooltip(if dirty {
                            "Save preferences"
                        } else {
                            "No unsaved changes"
                        })
                        .disabled(save_disabled)
                        .when(!save_disabled, |b| b.cursor_pointer())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.commit_assertion(cx);
                            this.save_config(cx);
                        })),
                )
                .when(dirty, |d| {
                    d.child(
                        Button::new("daily-revert")
                            .px(px(space::LG))
                            .label("Revert")
                            .tooltip("Discard unsaved changes and reload")
                            .disabled(self.busy)
                            .when(!self.busy, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_field = None;
                                this.creating_field = false;
                                this.open_assertion = None;
                                this.creating_assertion = false;
                                this.a_timeout_error = None;
                                this.path_picker = None;
                                this.error.clear();
                                this.notice.clear();
                                this.reload(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(ui::pill("Unsaved changes", p.q_warn, &p))
                })
                .when(!dirty && !self.notice.is_empty(), |d| {
                    d.child(ui::muted(self.notice.clone(), &p))
                })
                .into_any_element(),
        )
    }
}

impl Render for DailyToolsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let body = match self.tool {
            ToolId::Sessions => self.render_sessions(cx),
            ToolId::Journeys => self.render_journeys(window, cx),
            ToolId::CustomFields => self.render_fields(window, cx),
            ToolId::Assertions => self.render_assertions(window, cx),
            ToolId::Repeat => self.render_repeat(window, cx),
            ToolId::SavedFilters => self.render_views(cx),
            _ => self.render_notes(window, cx),
        };
        let inline_footer = if self.external_footer {
            None
        } else {
            self.render_footer(cx)
        };
        let config_tool = matches!(
            self.tool,
            ToolId::Journeys | ToolId::CustomFields | ToolId::Assertions
        );
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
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
                                Button::new("daily-err-dismiss")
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
            .when(!self.notice.is_empty() && !config_tool, |d| {
                d.child(
                    div()
                        .rounded(px(radii::CALLOUT))
                        .overflow_hidden()
                        .border_1()
                        .border_color(p.banner_border(BannerTone::Info).to_hsla())
                        .child(ui::banner(
                            BannerTone::Info,
                            self.notice.clone(),
                            vec![
                                Button::new("daily-notice-dismiss")
                                    .icon(IconName::X)
                                    .small()
                                    .ghost()
                                    .tooltip("Dismiss")
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.notice.clear();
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

    #[test]
    fn daily_validation_and_labels() {
        assert_eq!(validate_u32_range("5000", 1, 3_600_000), Ok(5000));
        assert!(validate_u32_range("0", 1, 3_600_000).is_err());
        assert!(validate_u32_range("abc", 1, 1000).is_err());
        assert_eq!(short_correlation_id("short-id"), "short-id");
        assert_eq!(short_correlation_id("1234567890123"), "123456789012…");
        assert_eq!(
            capture_dropdown_label("GET", Some(200), "https://api.example.com/v1/items?a=1")
                .as_ref(),
            "GET 200 /v1/items?a=1"
        );
    }
}
