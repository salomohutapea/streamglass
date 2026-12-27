//! Tools ▸ Compare (`TestingTools.tsx` Compare tab, `CaptureDiff.tsx`, `capture-tools.mjs`).
//!
//! Pure comparison helpers ported from `capture-tools.mjs` (`captureMap`, `compareCaptures`,
//! `comparisonText`, `pathSegments`, `bodyRecord`) work on the serialized `CaptureRecord` JSON.
//! The view picks two captures (or pasted/custom JSON), runs the comparison off the main thread,
//! turns both pretty texts into a unified patch with [`super::unified_patch`], parses it with
//! `DiffFile::parse` and shows it in a `DiffState`/`Diff` side-by-side (or unified) view with the
//! "Changed paths" list underneath.
//!
//! Note: `serde_json` decodes numbers, so very large integer identifiers can lose their exact
//! lexeme (the JS port keeps raw lexemes). Everything else matches the reference.

use std::collections::BTreeMap;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{
    Diff, DiffChangeIndicator, DiffFile, DiffHoverHighlight, DiffHunkSeparator, DiffMode, DiffState,
};
use gpui_kit::component::input::{Editor, EditorState, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div,
};
use serde_json::Value;

use std::time::Duration;

use super::ui;
use crate::components::TooltipText as _;
use crate::components::editor_support;
use crate::components::motion::fade_in;
use crate::components::text_field;
use crate::theme::{BannerTone, motion, radii, space, typography};

/// Changes kept in the "Changed paths" list.
pub const MAX_LISTED_CHANGES: usize = 500;
/// Retained source text budget for one comparison (both captures).
pub const COMPARE_BUDGET: usize = 80 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompareSection {
    Request,
    #[default]
    Response,
    Events,
}

impl CompareSection {
    pub const ALL: [CompareSection; 3] = [Self::Request, Self::Response, Self::Events];
    pub fn key(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Response => "response",
            Self::Events => "events",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Request => "Request",
            Self::Response => "Response",
            Self::Events => "SSE events",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventKey {
    #[default]
    Sequence,
    Id,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompareOptions {
    pub section: CompareSection,
    pub ignore_fields: Vec<String>,
    pub event_key: EventKey,
    pub body_only: bool,
    pub focus_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Comparison {
    pub changes: Vec<Change>,
    pub total_changes: usize,
    pub incomplete: bool,
    pub limited: bool,
    pub warnings: Vec<String>,
}

/// JSON Pointer child (`~` → `~0`, `/` → `~1`).
pub fn child_path(path: &str, key: &str) -> String {
    format!("{path}/{}", key.replace('~', "~0").replace('/', "~1"))
}

/// A field is ignored by bare key, by JSON Pointer path, or by dotted path.
pub fn ignored(fields: &[String], key: &str, path: &str) -> bool {
    let dotted = path.strip_prefix('/').unwrap_or(path).replace('/', ".");
    fields.iter().any(|f| f == key || f == path || *f == dotted)
}

/// Parse a comma/newline separated ignore list.
pub fn parse_ignore_list(text: &str) -> Vec<String> {
    text.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn scalar_lexeme(value: &Value) -> String {
    match value {
        Value::Object(m) if m.is_empty() => "{}".into(),
        Value::Array(a) if a.is_empty() => "[]".into(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn flatten(value: &Value, path: &str, fields: &[String], out: &mut BTreeMap<String, String>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                let next = child_path(path, key);
                if !ignored(fields, key, &next) {
                    flatten(child, &next, fields, out);
                }
            }
        }
        Value::Array(items) if !items.is_empty() => {
            for (index, child) in items.iter().enumerate() {
                let key = index.to_string();
                let next = child_path(path, &key);
                if !ignored(fields, &key, &next) {
                    flatten(child, &next, fields, out);
                }
            }
        }
        other => {
            out.insert(path.to_string(), scalar_lexeme(other));
        }
    }
}

fn flatten_body(
    text: Option<&str>,
    path: &str,
    fields: &[String],
    out: &mut BTreeMap<String, String>,
) {
    let Some(text) = text else { return };
    match serde_json::from_str::<Value>(text) {
        Ok(value) => flatten(&value, path, fields, out),
        Err(_) => {
            out.insert(path.to_string(), text.to_string());
        }
    }
}

fn header_pairs(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|pair| {
                let pair = pair.as_array()?;
                let name = pair.first()?.as_str()?.to_string();
                let value = pair.get(1).map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                })?;
                Some((name, value))
            })
            .collect(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string()),
                )
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn field_text(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

fn event_key_of(event: &Value, index: usize, key: EventKey) -> String {
    match key {
        EventKey::Id => field_text(event, "id").unwrap_or_else(|| format!("missing-{index}")),
        EventKey::Sequence => field_text(event, "sequence").unwrap_or_else(|| index.to_string()),
    }
}

/// `captureMap`: every comparable leaf of one capture, keyed by JSON Pointer.
pub fn capture_map(record: &Value, options: &CompareOptions) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let fields = &options.ignore_fields;
    if options.body_only {
        if !ignored(fields, "body", "/body") {
            let body = record
                .get("response")
                .and_then(|r| str_field(r, "body"))
                .unwrap_or("");
            flatten_body(Some(body), "/body", fields, &mut out);
        }
        return out;
    }
    match options.section {
        CompareSection::Events => {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            let events = record
                .get("events")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for (index, event) in events.iter().enumerate() {
                let key = event_key_of(event, index, options.event_key);
                let occurrence = counts.entry(key.clone()).or_default();
                let path = format!("{}/{}", child_path("/events", &key), occurrence);
                *occurrence += 1;
                for field in ["event", "id", "retry"] {
                    let field_path = child_path(&path, field);
                    if let Some(value) = field_text(event, field)
                        && !ignored(fields, field, &field_path)
                    {
                        out.insert(field_path, value);
                    }
                }
                let data_path = format!("{path}/data");
                if !ignored(fields, "data", &data_path) {
                    flatten_body(str_field(event, "data"), &data_path, fields, &mut out);
                }
            }
        }
        section => {
            let name = section.key();
            let empty = Value::Object(Default::default());
            let message = record.get(name).filter(|v| v.is_object()).unwrap_or(&empty);
            let scalar_fields: &[&str] = if section == CompareSection::Request {
                &["method", "url"]
            } else {
                &["statusCode", "reason"]
            };
            for field in scalar_fields {
                let value = field_text(message, field).or_else(|| {
                    (section == CompareSection::Request)
                        .then(|| field_text(record, field))
                        .flatten()
                });
                let path = format!("/{name}/{field}");
                if let Some(value) = value
                    && !ignored(fields, field, &path)
                {
                    out.insert(path, value);
                }
            }
            let lower_fields: Vec<String> = fields.iter().map(|f| f.to_lowercase()).collect();
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for (key, value) in header_pairs(message.get("headers")) {
                let lower = key.to_lowercase();
                let count = counts.entry(lower.clone()).or_default();
                let path = format!(
                    "{}/{}",
                    child_path(&format!("/{name}/headers"), &lower),
                    count
                );
                *count += 1;
                if !ignored(&lower_fields, &lower, &path) {
                    out.insert(path, value);
                }
            }
            if !ignored(fields, "body", &format!("/{name}/body")) {
                flatten_body(
                    str_field(message, "body"),
                    &format!("/{name}/body"),
                    fields,
                    &mut out,
                );
            }
        }
    }
    out
}

/// `incomplete`: a capture whose retained content cannot establish equality.
pub fn is_incomplete(record: &Value, section: CompareSection) -> bool {
    let truthy = |v: Option<&Value>| {
        v.is_some_and(|v| !(v.is_null() || v == &Value::Bool(false) || v.as_str() == Some("")))
    };
    let message = record.get(section.key());
    str_field(record, "state") != Some("complete")
        || truthy(record.get("captureWarning"))
        || truthy(record.get("truncated"))
        || truthy(record.get("eventsTruncated"))
        || message.is_some_and(|m| {
            truthy(m.get("bodyUnavailable"))
                || truthy(m.get("bodyTruncated"))
                || truthy(m.get("truncated"))
        })
        || (section == CompareSection::Events
            && record
                .get("eventCount")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > record
                    .get("events")
                    .and_then(Value::as_array)
                    .map_or(0, |a| a.len() as u64))
}

fn source_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.len(),
        Value::Array(items) => items.iter().map(source_bytes).sum(),
        Value::Object(map) => map
            .iter()
            .filter(|(k, _)| !is_binary_key(k))
            .map(|(k, v)| k.len() + source_bytes(v))
            .sum(),
        _ => 0,
    }
}

fn is_binary_key(key: &str) -> bool {
    let k = key.to_lowercase();
    [
        "base64", "raw", "log", "bytes", "preview", "decoded", "payload", "wire", "hex",
    ]
    .iter()
    .any(|p| k.contains(p))
}

/// `compareCaptures`.
pub fn compare_captures(left: &Value, right: &Value, options: &CompareOptions) -> Comparison {
    let budget_part = |r: &Value| match options.section {
        CompareSection::Events => r.get("events").map(source_bytes).unwrap_or(0),
        s => {
            r.get(s.key()).map(source_bytes).unwrap_or(0)
                + r.get("url").map(source_bytes).unwrap_or(0)
        }
    };
    if budget_part(left) + budget_part(right) > COMPARE_BUDGET {
        return Comparison {
            limited: true,
            incomplete: true,
            warnings: vec![
                "Comparison not evaluated: retained source text exceeds the 80 MiB comparison budget. Choose smaller captures.".into(),
            ],
            ..Default::default()
        };
    }
    let a = capture_map(left, options);
    let b = capture_map(right, options);
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut result = Comparison::default();
    for path in keys {
        let (before, after) = (a.get(path), b.get(path));
        if before != after {
            result.total_changes += 1;
            if result.changes.len() < MAX_LISTED_CHANGES {
                result.changes.push(Change {
                    path: path.clone(),
                    before: before.cloned(),
                    after: after.cloned(),
                });
            }
        }
    }
    result.incomplete =
        is_incomplete(left, options.section) || is_incomplete(right, options.section);
    if result.incomplete {
        result.warnings.push("At least one capture is incomplete; matching retained content does not establish equality.".into());
    }
    result
}

fn format_value(
    value: &Value,
    path: &str,
    fields: &[String],
    depth: usize,
    sort_keys: bool,
) -> String {
    let pad = "  ".repeat(depth + 1);
    let close = "  ".repeat(depth);
    match value {
        Value::Object(map) if !map.is_empty() => {
            let mut entries: Vec<(String, String)> = map
                .iter()
                .filter_map(|(key, child)| {
                    let next = child_path(path, key);
                    (!ignored(fields, key, &next)).then(|| {
                        (
                            key.clone(),
                            format_value(child, &next, fields, depth + 1, sort_keys),
                        )
                    })
                })
                .collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(&b.0));
            }
            if entries.is_empty() {
                return "{}".into();
            }
            let body: Vec<String> = entries
                .iter()
                .map(|(k, t)| format!("{pad}{}: {t}", serde_json::to_string(k).unwrap_or_default()))
                .collect();
            format!("{{\n{}\n{close}}}", body.join(",\n"))
        }
        Value::Array(items) if !items.is_empty() => {
            let entries: Vec<String> = items
                .iter()
                .enumerate()
                .filter_map(|(i, child)| {
                    let key = i.to_string();
                    let next = child_path(path, &key);
                    (!ignored(fields, &key, &next)).then(|| {
                        format!(
                            "{pad}{}",
                            format_value(child, &next, fields, depth + 1, sort_keys)
                        )
                    })
                })
                .collect();
            if entries.is_empty() {
                "[]".into()
            } else {
                format!("[\n{}\n{close}]", entries.join(",\n"))
            }
        }
        other => scalar_lexeme(other),
    }
}

fn format_body(text: &str, path: &str, fields: &[String], depth: usize) -> String {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => format_value(&value, path, fields, depth, true),
        Err(_) => serde_json::to_string(text).unwrap_or_default(),
    }
}

fn format_object(entries: &[(String, String)], depth: usize) -> String {
    if entries.is_empty() {
        return "{}".into();
    }
    let pad = "  ".repeat(depth + 1);
    let body: Vec<String> = entries
        .iter()
        .map(|(k, t)| format!("{pad}{}: {t}", serde_json::to_string(k).unwrap_or_default()))
        .collect();
    format!("{{\n{}\n{}}}", body.join(",\n"), "  ".repeat(depth))
}

/// Pretty-print JSON keeping key order (for editors); errors on invalid JSON.
pub fn format_json(text: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    Ok(format_value(&value, "", &[], 0, false))
}

/// `comparisonText`: pretty JSON for the side-by-side diff with the same ignore rules.
pub fn comparison_text(record: &Value, options: &CompareOptions) -> String {
    let fields = &options.ignore_fields;
    if options.body_only {
        let body = record
            .get("response")
            .and_then(|r| str_field(r, "body"))
            .unwrap_or("");
        return format_body(body, "/body", fields, 0);
    }
    if options.section == CompareSection::Events {
        let events = record
            .get("events")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parts: Vec<String> = events
            .iter()
            .enumerate()
            .map(|(index, event)| {
                let key = event_key_of(event, index, options.event_key);
                let path = format!("{}/0", child_path("/events", &key));
                let mut entries = Vec::new();
                for field in ["sequence", "event", "id", "retry"] {
                    if let Some(v) = event.get(field).filter(|v| !v.is_null())
                        && !ignored(fields, field, &child_path(&path, field))
                    {
                        entries.push((
                            field.to_string(),
                            serde_json::to_string(v).unwrap_or_default(),
                        ));
                    }
                }
                if let Some(data) = str_field(event, "data")
                    && !ignored(fields, "data", &format!("{path}/data"))
                {
                    entries.push((
                        "data".into(),
                        format_body(data, &format!("{path}/data"), fields, 2),
                    ));
                }
                format!("  {}", format_object(&entries, 1))
            })
            .collect();
        return if parts.is_empty() {
            "[]".into()
        } else {
            format!("[\n{}\n]", parts.join(",\n"))
        };
    }
    let name = options.section.key();
    let empty = Value::Object(Default::default());
    let message = record.get(name).filter(|v| v.is_object()).unwrap_or(&empty);
    let mut entries = Vec::new();
    let scalar_fields: &[&str] = if options.section == CompareSection::Request {
        &["method", "url"]
    } else {
        &["statusCode", "reason"]
    };
    for field in scalar_fields {
        let value = message.get(*field).filter(|v| !v.is_null()).or_else(|| {
            (options.section == CompareSection::Request)
                .then(|| record.get(*field))
                .flatten()
        });
        if let Some(value) = value
            && !ignored(fields, field, &format!("/{name}/{field}"))
        {
            entries.push((
                field.to_string(),
                serde_json::to_string(value).unwrap_or_default(),
            ));
        }
    }
    let lower_fields: Vec<String> = fields.iter().map(|f| f.to_lowercase()).collect();
    let mut names: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (key, value) in header_pairs(message.get("headers")) {
        let lower = key.to_lowercase();
        let list = names.entry(lower.clone()).or_default();
        let path = format!(
            "{}/{}",
            child_path(&format!("/{name}/headers"), &lower),
            list.len()
        );
        if !ignored(&lower_fields, &lower, &path) {
            list.push(value);
        }
    }
    let headers: Vec<(String, String)> = names
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(n, v)| {
            let text = if v.len() == 1 {
                serde_json::to_string(&v[0]).unwrap_or_default()
            } else {
                format!(
                    "[{}]",
                    v.iter()
                        .map(|x| serde_json::to_string(x).unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            (n, text)
        })
        .collect();
    if !ignored(fields, "headers", &format!("/{name}/headers")) {
        entries.push(("headers".into(), format_object(&headers, 1)));
    }
    if message.get("bodyUnavailable").and_then(Value::as_bool) == Some(true) {
        entries.push(("body".into(), "\"(body not retained)\"".into()));
    } else if let Some(body) = str_field(message, "body").filter(|b| !b.is_empty())
        && !ignored(fields, "body", &format!("/{name}/body"))
    {
        entries.push((
            "body".into(),
            format_body(body, &format!("/{name}/body"), fields, 1),
        ));
    }
    format_object(&entries, 0)
}

/// `pathSegments`: `data`, `$.data.flights[0]` or the JSON Pointer `/data/flights/0`.
pub fn path_segments(path: &str) -> Vec<String> {
    let value = path.trim();
    if value.is_empty() {
        return Vec::new();
    }
    if let Some(rest) = value.strip_prefix('/') {
        return rest
            .split('/')
            .map(|p| p.replace("~1", "/").replace("~0", "~"))
            .collect();
    }
    let rest = value.strip_prefix('$').unwrap_or(value);
    let rest = rest.strip_prefix('.').unwrap_or(rest);
    let mut out = Vec::new();
    let mut chars = rest.chars().peekable();
    let mut current = String::new();
    while let Some(c) = chars.next() {
        match c {
            '.' => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
            }
            '[' => {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                let mut inner = String::new();
                for d in chars.by_ref() {
                    if d == ']' {
                        break;
                    }
                    inner.push(d);
                }
                let trimmed = inner.trim_matches(|c| c == '"' || c == '\'');
                out.push(trimmed.to_string());
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Select part of a JSON text by segments; `None` when the path is missing or the text invalid.
pub fn select_text(text: &str, segments: &[String]) -> Option<String> {
    let mut node: Value = serde_json::from_str(text).ok()?;
    for segment in segments {
        node = match node {
            Value::Object(mut map) => map.remove(segment)?,
            Value::Array(mut items) => {
                let index: usize = segment.parse().ok()?;
                (index < items.len()).then(|| items.swap_remove(index))?
            }
            _ => return None,
        };
    }
    serde_json::to_string(&node).ok()
}

/// `bodyRecord`: custom/pasted JSON compares bodies only, so captures are reduced to their
/// request/response body (or SSE data as one JSON array), optionally focused on a path.
pub fn body_record(record: &Value, section: CompareSection, focus_path: &str) -> Value {
    let segments = path_segments(focus_path);
    let missing = "\"(path not found)\"".to_string();
    let focus = |text: &str| {
        if segments.is_empty() {
            text.to_string()
        } else {
            select_text(text, &segments).unwrap_or_else(|| missing.clone())
        }
    };
    if let Some(custom) = str_field(record, "custom") {
        return serde_json::json!({ "state": "complete", "response": { "body": focus(custom) } });
    }
    let text = if section == CompareSection::Events {
        let events = record
            .get("events")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parts: Vec<String> = events
            .iter()
            .map(|event| match event.get("data") {
                Some(Value::String(data)) => {
                    if serde_json::from_str::<Value>(data).is_ok() {
                        focus(data)
                    } else if segments.is_empty() {
                        serde_json::to_string(data).unwrap_or_default()
                    } else {
                        missing.clone()
                    }
                }
                other => serde_json::to_string(other.unwrap_or(&Value::Null)).unwrap_or_default(),
            })
            .collect();
        format!("[{}]", parts.join(","))
    } else {
        focus(
            record
                .get(section.key())
                .and_then(|m| str_field(m, "body"))
                .unwrap_or(""),
        )
    };
    let state = if is_incomplete(record, section) {
        "partial"
    } else {
        "complete"
    };
    serde_json::json!({ "state": state, "response": { "body": text } })
}

/// Everything the view needs from one comparison run.
#[derive(Debug, Clone, Default)]
pub struct CompareOutcome {
    pub comparison: Comparison,
    pub original: String,
    pub modified: String,
    pub patch: String,
}

/// Run a full comparison: when either side is custom JSON both are reduced to bodies.
pub fn run_comparison(
    left: &Value,
    right: &Value,
    options: &CompareOptions,
    labels: (&str, &str),
) -> CompareOutcome {
    let custom = left.get("custom").is_some() || right.get("custom").is_some();
    let (left, right, options) = if custom || !options.focus_path.trim().is_empty() {
        let opts = CompareOptions {
            body_only: true,
            ..options.clone()
        };
        (
            body_record(left, options.section, &options.focus_path),
            body_record(right, options.section, &options.focus_path),
            opts,
        )
    } else {
        (left.clone(), right.clone(), options.clone())
    };
    let comparison = compare_captures(&left, &right, &options);
    if comparison.limited {
        return CompareOutcome {
            comparison,
            ..Default::default()
        };
    }
    let original = comparison_text(&left, &options);
    let modified = comparison_text(&right, &options);
    let patch = if original == modified {
        String::new()
    } else {
        super::unified_patch(
            &format!("{}.json", labels.0),
            &format!("{}.json", labels.1),
            &ensure_newline(&original),
            &ensure_newline(&modified),
            3,
        )
    };
    CompareOutcome {
        comparison,
        original,
        modified,
        patch,
    }
}

fn ensure_newline(text: &str) -> String {
    if text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{text}\n")
    }
}

/// Parse a unified patch into diff files with JSON highlighting.
pub fn diff_files(patch: &str) -> Result<Vec<DiffFile>, String> {
    if patch.trim().is_empty() {
        return Ok(Vec::new());
    }
    DiffFile::parse(patch)
        .map(|files| files.into_iter().map(|f| f.with_language("json")).collect())
        .map_err(|e| format!("{e:?}"))
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

/// Which capture (or pasted JSON) one side of the comparison uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareSource {
    None,
    Capture(String),
    Custom,
}

fn short_value(value: &str) -> String {
    const MAX: usize = 48;
    if value.chars().count() > MAX {
        let mut out: String = value.chars().take(MAX).collect();
        out.push('…');
        out
    } else {
        value.to_string()
    }
}

/// Tools ▸ Compare panel.
pub struct ComparePanel {
    pub left: CompareSource,
    pub right: CompareSource,
    left_custom: Entity<EditorState>,
    right_custom: Entity<EditorState>,
    query: Entity<InputState>,
    ignore: Entity<InputState>,
    focus_path: Entity<InputState>,
    section: CompareSection,
    event_key: EventKey,
    mode: DiffMode,
    wrap_lines: bool,
    diff: Entity<DiffState>,
    outcome: Option<CompareOutcome>,
    outcome_seq: u64,
    pending: bool,
    error: String,
    notice: String,
    /// Side the next picked capture goes to.
    picking_right: bool,
    /// Capture list visibility; `None` = open until both sides are chosen (Electron's compact
    /// `Choose capture` / `Pick A and B` toggle).
    list_open: Option<bool>,
    capture_list_scroll: ScrollHandle,
    parent_scroll: Option<ScrollHandle>,
    copied_patch: bool,
    copied_path_idx: Option<usize>,
    _subscriptions: Vec<Subscription>,
}

impl ComparePanel {
    pub fn new(selected: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                EditorState::new(window, cx)
                    .language("json")
                    .line_number(true)
                    .searchable(true)
                    .replaceable(true)
                    .soft_wrap(true)
                    .scroll_bounce(false)
                    .scroll_beyond_last_line(Some(0))
                    .context_menu(true)
                    .placeholder("Paste JSON")
            })
        };
        let left_custom = editor(window, cx);
        let right_custom = editor(window, cx);
        let query = ui::input(window, cx, "Search captures", "");
        let subscriptions = vec![
            editor_support::observe_editor_search(&left_custom, window, cx),
            editor_support::observe_editor_search(&right_custom, window, cx),
            cx.subscribe(&query, |_: &mut Self, _, _: &InputEvent, cx| cx.notify()),
            cx.observe(&crate::store(cx), |_: &mut Self, _, cx| cx.notify()),
        ];
        let diff = cx.new(|cx| {
            DiffState::new(Vec::<DiffFile>::new(), cx)
                .with_mode(DiffMode::Split)
                .with_context_lines(Some(3))
        });
        Self {
            left: selected
                .map(CompareSource::Capture)
                .unwrap_or(CompareSource::None),
            right: CompareSource::None,
            left_custom,
            right_custom,
            query,
            ignore: ui::input(
                window,
                cx,
                "timestamp, x-request-id, /response/body/data/id",
                "",
            ),
            focus_path: ui::input(window, cx, "Compare only this path, e.g. $.data.items", ""),
            section: CompareSection::Response,
            event_key: EventKey::Sequence,
            mode: DiffMode::Split,
            wrap_lines: false,
            diff,
            outcome: None,
            outcome_seq: 0,
            pending: false,
            error: String::new(),
            notice: String::new(),
            picking_right: false,
            list_open: None,
            capture_list_scroll: ScrollHandle::new(),
            parent_scroll: None,
            copied_patch: false,
            copied_path_idx: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn set_parent_scroll(&mut self, scroll: ScrollHandle) {
        self.parent_scroll = Some(scroll);
    }

    /// Route a capture into the panel (inspector ▸ "Compare captures…", Sessions ▸ compare).
    pub fn set_left(&mut self, id: String, cx: &mut Context<Self>) {
        self.left = CompareSource::Capture(id);
        self.picking_right = true;
        cx.notify();
    }

    pub fn set_right_custom(&mut self, json: String, window: &mut Window, cx: &mut Context<Self>) {
        self.right = CompareSource::Custom;
        self.right_custom
            .update(cx, |s, cx| s.set_value(json, window, cx));
        cx.notify();
    }

    fn source_summary(&self, side_right: bool, cx: &gpui_kit::App) -> (String, bool) {
        let source = if side_right { &self.right } else { &self.left };
        match source {
            CompareSource::None => ("Not chosen".to_string(), false),
            CompareSource::Custom => ("Custom JSON".to_string(), true),
            CompareSource::Capture(id) => {
                let store = crate::store(cx);
                let store = store.read(cx);
                let label = store
                    .snapshot
                    .records
                    .iter()
                    .find(|r| &r.id == id)
                    .map(|r| format!("{} {}", r.method, r.url))
                    .unwrap_or_else(|| format!("Capture {id}"));
                (label, true)
            }
        }
    }

    fn options(&self, cx: &gpui_kit::App) -> CompareOptions {
        CompareOptions {
            section: self.section,
            ignore_fields: parse_ignore_list(&ui::value_of(&self.ignore, cx)),
            event_key: self.event_key,
            body_only: false,
            focus_path: ui::value_of(&self.focus_path, cx),
        }
    }

    fn source_value(
        &self,
        source: &CompareSource,
        custom: &Entity<EditorState>,
        cx: &gpui_kit::App,
    ) -> Result<Value, String> {
        match source {
            CompareSource::None => Err("Choose two captures to compare.".into()),
            CompareSource::Custom => {
                let text = custom.read(cx).value().to_string();
                if text.trim().is_empty() {
                    return Err("Paste JSON to compare.".into());
                }
                Ok(serde_json::json!({ "custom": text }))
            }
            CompareSource::Capture(id) => {
                let bridge = crate::bridge(cx);
                let mut record = bridge
                    .get_record_detail(id.clone())
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "That capture is no longer available.".to_string())?;
                if let Some(req) = record.request.as_mut()
                    && req.has_stored_body()
                {
                    req.body = bridge
                        .load_full_body(id.clone(), streamglass_core::BodySide::Request)
                        .map_err(|e| e.to_string())?;
                }
                if let Some(resp) = record.response.as_mut()
                    && resp.has_stored_body()
                {
                    resp.body = bridge
                        .load_full_body(id.clone(), streamglass_core::BodySide::Response)
                        .map_err(|e| e.to_string())?;
                }
                if record.events_file.as_deref().is_some_and(|s| !s.is_empty()) {
                    record.events = bridge
                        .load_all_events(id.clone())
                        .map_err(|e| e.to_string())?;
                }
                serde_json::to_value(record).map_err(|e| e.to_string())
            }
        }
    }

    pub fn compare(&mut self, cx: &mut Context<Self>) {
        let left = self.source_value(&self.left, &self.left_custom, cx);
        let right = self.source_value(&self.right, &self.right_custom, cx);
        let (left, right) = match (left, right) {
            (Ok(l), Ok(r)) => (l, r),
            (Err(e), _) | (_, Err(e)) => {
                self.error = e;
                cx.notify();
                return;
            }
        };
        let options = self.options(cx);
        self.pending = true;
        self.error.clear();
        self.notice.clear();
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { run_comparison(&left, &right, &options, ("A", "B")) });
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let _ = this.update(cx, |this, cx| {
                this.pending = false;
                match diff_files(&outcome.patch) {
                    Ok(files) => {
                        let mode = this.mode;
                        this.diff.update(cx, |d, cx| {
                            d.set_files(files, cx);
                            d.set_mode(mode, cx);
                        });
                    }
                    Err(e) => this.error = format!("Could not render the diff: {e}"),
                }
                this.outcome_seq = this.outcome_seq.wrapping_add(1);
                this.outcome = Some(outcome);
                cx.notify();
            });
        })
        .detach();
    }

    fn render_picker(&self, side_right: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let source = if side_right { &self.right } else { &self.left };
        let label = if side_right { "B" } else { "A" };
        let (summary, has_source) = self.source_summary(side_right, cx);
        let active = self.picking_right == side_right;
        let custom = matches!(source, CompareSource::Custom);
        let editor = if side_right {
            self.right_custom.clone()
        } else {
            self.left_custom.clone()
        };
        let summary_tip = summary.clone();
        div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .p(px(space::MD))
            .rounded(px(radii::CARD))
            .border_1()
            .border_color(if active {
                p.accent.to_hsla()
            } else {
                p.line.to_hsla()
            })
            .bg(if active {
                p.accent.mix(p.panel, 6.0).to_hsla()
            } else {
                p.panel.to_hsla()
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .child(ui::badge(
                        label,
                        if active { p.accent } else { p.muted },
                        &p,
                    ))
                    .child(
                        div()
                            .id(SharedString::from(format!("cmp-summary-{label}")))
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_size(px(typography::H3))
                            .text_color(if has_source {
                                p.text.to_hsla()
                            } else {
                                p.muted.to_hsla()
                            })
                            .when(has_source, |d| d.tooltip_text(summary_tip))
                            .child(SharedString::from(summary)),
                    )
                    .when(has_source, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("clear-{label}")))
                                .icon(IconName::X)
                                .small()
                                .ghost()
                                .tooltip(format!("Clear {label}"))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if side_right {
                                        this.right = CompareSource::None;
                                    } else {
                                        this.left = CompareSource::None;
                                    }
                                    this.picking_right = side_right;
                                    this.list_open = Some(true);
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("pick-{label}")))
                            .label("Pick")
                            .small()
                            .selected(active && !custom)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.picking_right = side_right;
                                this.list_open = Some(true);
                                if side_right {
                                    if this.right == CompareSource::Custom {
                                        this.right = CompareSource::None;
                                    }
                                } else if this.left == CompareSource::Custom {
                                    this.left = CompareSource::None;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("custom-{label}")))
                            .label("Custom JSON")
                            .small()
                            .selected(custom)
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if side_right {
                                    this.right = CompareSource::Custom;
                                } else {
                                    this.left = CompareSource::Custom;
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when(custom, |d| {
                d.child(
                    div().h(px(140.0)).flex_none().overflow_hidden().child(
                        editor_support::wrap_editor(
                            &editor,
                            Editor::new(&editor)
                                .h(px(140.0))
                                .aria_label(format!("Custom JSON {label}")),
                            self.parent_scroll.clone(),
                        ),
                    ),
                )
            })
    }

    fn render_capture_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let query = ui::value_of(&self.query, cx);
        let filtering = !query.trim().is_empty();
        let store = crate::store(cx);
        let matching: Vec<(String, String, String, Option<u16>)> = store
            .read(cx)
            .snapshot
            .records
            .iter()
            .filter(|r| r.kind != "tunnel")
            .filter(|r| ui::matches_list_search(&query, &[&r.url, &r.method, &r.id]))
            .map(|r| (r.id.clone(), r.method.clone(), r.url.clone(), r.status_code))
            .collect();
        let total_matching = matching.len();
        let rows: Vec<_> = matching.into_iter().take(200).collect();
        let left_id = match &self.left {
            CompareSource::Capture(id) => Some(id.as_str()),
            _ => None,
        };
        let right_id = match &self.right {
            CompareSource::Capture(id) => Some(id.as_str()),
            _ => None,
        };
        let mut list = div()
            .id("compare-capture-list")
            .max_h(px(184.0))
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.capture_list_scroll)
            .flex()
            .flex_col()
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
                    .text_center()
                    .py(px(space::XL))
                    .px(px(space::LG))
                    .child(ui::icon(IconName::Search, 18.0, p.muted))
                    .child(ui::muted(
                        if filtering {
                            format!("No captures matching “{}”", query.trim())
                        } else {
                            "No captures yet — capture traffic or choose Custom JSON above."
                                .to_string()
                        },
                        &p,
                    ))
                    .when(filtering, |d| {
                        d.child(
                            Button::new("cmp-clear-query")
                                .small()
                                .label("Clear search")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    ui::set_input(&this.query, "", window, cx);
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        for (index, (id, method, url, status)) in rows.into_iter().enumerate() {
            let is_left = left_id == Some(id.as_str());
            let is_right = right_id == Some(id.as_str());
            let selected = is_left || is_right;
            let side_tag = match (is_left, is_right) {
                (true, true) => Some("A·B"),
                (true, false) => Some("A"),
                (false, true) => Some("B"),
                (false, false) => None,
            };
            let row_id = id.clone();
            let tip = format!("{method} {url}");
            let status_fg = if selected {
                match status {
                    Some(500..=599) => p.selection_danger,
                    Some(400..=499) => p.selection_post,
                    Some(200..=299) => p.selection_get,
                    _ => p.selection_muted,
                }
            } else {
                p.status_color(status)
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("cmp-row-{id}")))
                    .flex()
                    .gap(px(space::MD))
                    .px(px(space::MD))
                    .h(px(26.0))
                    .items_center()
                    .text_size(px(typography::TOOLBAR_LABEL))
                    .tooltip_text(tip)
                    .bg(if selected {
                        p.selection.to_hsla()
                    } else if index % 2 == 1 {
                        p.row_b.to_hsla()
                    } else {
                        p.row_a.to_hsla()
                    })
                    .when(selected, |d| {
                        d.text_color(p.selection_text.to_hsla())
                            .hover(|s| s.bg(p.selection_hover.to_hsla()))
                    })
                    .when(!selected, |d| d.hover(|s| s.bg(p.row_hover.to_hsla())))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let source = CompareSource::Capture(row_id.clone());
                        if this.picking_right {
                            this.right = source;
                        } else {
                            this.left = source;
                            this.picking_right = true;
                        }
                        cx.notify();
                    }))
                    .flex_none()
                    .child(
                        div()
                            .flex_none()
                            .w(px(52.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(
                                if selected {
                                    p.method_color_selected(&method)
                                } else {
                                    p.method_color(&method)
                                }
                                .to_hsla(),
                            )
                            .child(SharedString::from(method)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .child(SharedString::from(url)),
                    )
                    .when_some(side_tag, |d, tag| d.child(ui::badge(tag, p.accent, &p)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(36.0))
                            .flex()
                            .justify_end()
                            .text_color(status_fg.to_hsla())
                            .child(SharedString::from(
                                status.map(|s| s.to_string()).unwrap_or_else(|| "—".into()),
                            )),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .child(ui::nested_scroll_box(
                self.capture_list_scroll.clone(),
                list,
            ))
            .when(total_matching > 200, |d| {
                d.child(ui::muted(
                    format!("Showing 200 of {total_matching} — search to narrow"),
                    &p,
                ))
            })
    }
}

impl Render for ComparePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let mut section_buttons = div().flex().gap(px(space::XS));
        for section in CompareSection::ALL {
            section_buttons = section_buttons.child(
                Button::new(SharedString::from(format!("cmp-section-{}", section.key())))
                    .label(section.label())
                    .small()
                    .selected(self.section == section)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.section = section;
                        cx.notify();
                    })),
            );
        }
        let split = self.mode == DiffMode::Split;
        let outcome = self.outcome.clone();
        let both_chosen = matches!(self.left, CompareSource::Capture(_) | CompareSource::Custom)
            && matches!(
                self.right,
                CompareSource::Capture(_) | CompareSource::Custom
            );
        let any_chosen = self.left != CompareSource::None || self.right != CompareSource::None;
        let list_open = self.list_open.unwrap_or(!both_chosen);
        let active_side_label = if self.picking_right { "B" } else { "A" };
        let capture_picker =
            div()
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .child(ui::disclosure_header(
                    "cmp-list-toggle",
                    if both_chosen {
                        format!("Choose capture (picking {active_side_label})")
                    } else {
                        format!("Pick capture for {active_side_label}")
                    },
                    list_open,
                    &p,
                    cx.listener(move |this, _, _, cx| {
                        this.list_open = Some(!list_open);
                        cx.notify();
                    }),
                ));
        let compare_disabled = self.pending || !both_chosen;
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
            .child(
                div()
                    .flex()
                    .gap(px(space::MD))
                    .child(self.render_picker(false, cx))
                    .child(self.render_picker(true, cx)),
            )
            .child(if list_open {
                capture_picker
                    .child(text_field(&self.query, &p))
                    .child(self.render_capture_list(cx))
            } else {
                capture_picker
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_end()
                    .gap(px(space::LG))
                    .child(ui::field("Compare", section_buttons, &p))
                    .when(self.section == CompareSection::Events, |d| {
                        d.child(ui::field(
                            "Match SSE events by",
                            div()
                                .flex()
                                .gap(px(space::XS))
                                .child(
                                    Button::new("cmp-key-seq")
                                        .label("Sequence")
                                        .small()
                                        .selected(self.event_key == EventKey::Sequence)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.event_key = EventKey::Sequence;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("cmp-key-id")
                                        .label("Event ID")
                                        .small()
                                        .selected(self.event_key == EventKey::Id)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.event_key = EventKey::Id;
                                            cx.notify();
                                        })),
                                ),
                            &p,
                        ))
                    }),
            )
            .child(ui::grid(vec![
                ui::field("Ignore fields", text_field(&self.ignore, &p), &p).into_any_element(),
                ui::field("Compare only path", text_field(&self.focus_path, &p), &p)
                    .into_any_element(),
            ]))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(space::MD))
                    .items_center()
                    .child(
                        Button::new("cmp-run")
                            .primary()
                            .px(px(space::LG))
                            .label(if self.pending { "Comparing" } else { "Compare" })
                            .tooltip(if both_chosen {
                                "Compare side A and side B"
                            } else {
                                "Choose captures or Custom JSON for both A and B first"
                            })
                            .disabled(compare_disabled)
                            .when(!compare_disabled, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                    )
                    .child(
                        Button::new("cmp-swap")
                            .icon(IconName::ArrowLeftRight)
                            .px(px(space::LG))
                            .label("Swap A & B")
                            .disabled(!any_chosen || self.pending)
                            .when(any_chosen && !self.pending, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, window, cx| {
                                std::mem::swap(&mut this.left, &mut this.right);
                                let left_text = this.left_custom.read(cx).value().to_string();
                                let right_text = this.right_custom.read(cx).value().to_string();
                                this.left_custom
                                    .update(cx, |s, cx| s.set_value(right_text, window, cx));
                                this.right_custom
                                    .update(cx, |s, cx| s.set_value(left_text, window, cx));
                                if this.outcome.is_some()
                                    && this.left != CompareSource::None
                                    && this.right != CompareSource::None
                                {
                                    this.compare(cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .child(
                                Button::new("cmp-mode-split")
                                    .label("Split")
                                    .small()
                                    .selected(split)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mode = DiffMode::Split;
                                        this.diff
                                            .update(cx, |d, cx| d.set_mode(DiffMode::Split, cx));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("cmp-mode-unified")
                                    .label("Unified")
                                    .small()
                                    .selected(!split)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mode = DiffMode::Unified;
                                        this.diff
                                            .update(cx, |d, cx| d.set_mode(DiffMode::Unified, cx));
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("cmp-wrap")
                                    .label("Wrap")
                                    .small()
                                    .selected(self.wrap_lines)
                                    .tooltip("Wrap long lines in diff view")
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.wrap_lines = !this.wrap_lines;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        if !self.error.is_empty() {
            body = body.child(
                div()
                    .rounded(px(radii::CALLOUT))
                    .overflow_hidden()
                    .border_1()
                    .border_color(p.banner_border(BannerTone::Error).to_hsla())
                    .child(ui::banner(
                        BannerTone::Error,
                        self.error.clone(),
                        vec![
                            Button::new("cmp-err-dismiss")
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
            );
        }
        if !self.notice.is_empty() {
            body = body.child(
                div()
                    .rounded(px(radii::CALLOUT))
                    .overflow_hidden()
                    .border_1()
                    .border_color(p.banner_border(BannerTone::Info).to_hsla())
                    .child(ui::banner(
                        BannerTone::Info,
                        self.notice.clone(),
                        vec![
                            Button::new("cmp-notice-dismiss")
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
            );
        }
        if let Some(outcome) = outcome.filter(|_| !self.pending) {
            let c = &outcome.comparison;
            let (left_label, _) = self.source_summary(false, cx);
            let (right_label, _) = self.source_summary(true, cx);
            let mut result_block = div().flex().flex_col().gap(px(space::MD)).min_w(px(0.0));
            for warning in &c.warnings {
                result_block = result_block.child(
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
                        .child(div().flex_1().min_w(px(0.0)).child(warning.clone())),
                );
            }
            if c.limited {
                result_block = result_block.child(ui::strong("Comparison not evaluated"));
            } else if c.total_changes == 0 {
                result_block = result_block.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(space::MD))
                        .p(px(space::XL))
                        .rounded(px(radii::CARD))
                        .border_1()
                        .border_color(p.assertion_pass.mix(p.line, 35.0).to_hsla())
                        .bg(p.assertion_pass.mix(p.bg, 7.0).to_hsla())
                        .child(ui::icon(IconName::CircleCheck, 18.0, p.assertion_pass))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text.to_hsla())
                                .child(if c.incomplete {
                                    "No differences in retained content"
                                } else {
                                    "No differences found"
                                }),
                        ),
                );
            } else {
                let mut added = 0usize;
                let mut removed = 0usize;
                let mut modified = 0usize;
                for change in &c.changes {
                    match (&change.before, &change.after) {
                        (None, Some(_)) => added += 1,
                        (Some(_), None) => removed += 1,
                        _ => modified += 1,
                    }
                }
                let summary = format!(
                    "{} difference{}{}",
                    c.total_changes,
                    if c.total_changes == 1 { "" } else { "s" },
                    if c.incomplete {
                        " in retained content"
                    } else {
                        ""
                    }
                );
                let patch_text = outcome.patch.clone();
                let has_patch = !patch_text.is_empty();
                result_block = result_block.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(SharedString::from(summary)),
                        )
                        .when(added > 0, |d| {
                            d.child(ui::pill(format!("+{added} added"), p.lab_diff_added, &p))
                        })
                        .when(removed > 0, |d| {
                            d.child(ui::pill(
                                format!("−{removed} removed"),
                                p.lab_diff_removed,
                                &p,
                            ))
                        })
                        .when(modified > 0, |d| {
                            d.child(ui::pill(format!("~{modified} changed"), p.q_warn, &p))
                        })
                        .child(div().flex_1())
                        .when(has_patch, |d| {
                            d.child(
                                Button::new("cmp-copy-patch")
                                    .icon(if self.copied_patch {
                                        IconName::Check
                                    } else {
                                        IconName::Copy
                                    })
                                    .small()
                                    .ghost()
                                    .label(if self.copied_patch {
                                        "Copied"
                                    } else {
                                        "Copy patch"
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        ui::copy_text(patch_text.clone(), cx);
                                        this.copied_patch = true;
                                        cx.notify();
                                        cx.spawn(async move |this, cx| {
                                            cx.background_executor()
                                                .timer(Duration::from_millis(1500))
                                                .await;
                                            let _ = this.update(cx, |this, cx| {
                                                this.copied_patch = false;
                                                cx.notify();
                                            });
                                        })
                                        .detach();
                                    })),
                            )
                        }),
                );
                let diff_header = if split {
                    div()
                        .flex()
                        .items_center()
                        .px(px(space::MD))
                        .py(px(space::SM))
                        .bg(p.panel.to_hsla())
                        .border_b_1()
                        .border_color(p.line.to_hsla())
                        .text_size(px(typography::H3))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .items_center()
                                .gap(px(space::SM))
                                .pr(px(space::MD))
                                .child(ui::badge("A", p.lab_diff_removed, &p))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .text_color(p.text_secondary.to_hsla())
                                        .child(SharedString::from(left_label)),
                                ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .items_center()
                                .gap(px(space::SM))
                                .pl(px(space::MD))
                                .border_l_1()
                                .border_color(p.line.to_hsla())
                                .child(ui::badge("B", p.lab_diff_added, &p))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .text_color(p.text_secondary.to_hsla())
                                        .child(SharedString::from(right_label)),
                                ),
                        )
                } else {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .px(px(space::MD))
                        .py(px(space::SM))
                        .bg(p.panel.to_hsla())
                        .border_b_1()
                        .border_color(p.line.to_hsla())
                        .text_size(px(typography::H3))
                        .child(ui::badge("A", p.lab_diff_removed, &p))
                        .child(
                            div()
                                .max_w(px(260.0))
                                .truncate()
                                .text_color(p.text_secondary.to_hsla())
                                .child(SharedString::from(left_label)),
                        )
                        .child(ui::muted("→", &p))
                        .child(ui::badge("B", p.lab_diff_added, &p))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .text_color(p.text_secondary.to_hsla())
                                .child(SharedString::from(right_label)),
                        )
                };
                result_block = result_block.child(
                    div()
                        .flex()
                        .flex_col()
                        .rounded(px(radii::CARD))
                        .border_1()
                        .border_color(p.line.to_hsla())
                        .overflow_hidden()
                        .child(diff_header)
                        .child(
                            div().h(px(420.0)).child(
                                Diff::new(&self.diff)
                                    .line_number(true)
                                    .syntax_highlight(true)
                                    .header_visible(false)
                                    .hover_highlight(DiffHoverHighlight::Both)
                                    .hunk_separator(DiffHunkSeparator::LineInfo)
                                    .change_indicator(DiffChangeIndicator::Signs)
                                    .soft_wrap(self.wrap_lines),
                            ),
                        ),
                );
                let mono = ui::mono(cx);
                let mut paths_list = div()
                    .flex()
                    .flex_col()
                    .rounded(px(radii::CARD))
                    .border_1()
                    .border_color(p.line.to_hsla())
                    .overflow_hidden();
                for (idx, change) in c.changes.iter().enumerate() {
                    let (glyph, tone, detail_text) = match (&change.before, &change.after) {
                        (None, Some(after)) => (
                            "+",
                            p.lab_diff_added,
                            format!("only in B: {}", short_value(after)),
                        ),
                        (Some(before), None) => (
                            "−",
                            p.lab_diff_removed,
                            format!("only in A: {}", short_value(before)),
                        ),
                        (Some(before), Some(after)) => (
                            "~",
                            p.q_warn,
                            format!("{} → {}", short_value(before), short_value(after)),
                        ),
                        (None, None) => ("~", p.muted, String::new()),
                    };
                    let copy_path = change.path.clone();
                    let has_detail = !detail_text.is_empty();
                    let copied_this = self.copied_path_idx == Some(idx);
                    paths_list = paths_list.child(
                        div()
                            .id(SharedString::from(format!("cmp-path-{idx}")))
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .px(px(space::MD))
                            .py(px(space::XS))
                            .bg(if idx % 2 == 1 {
                                p.row_b.to_hsla()
                            } else {
                                p.row_a.to_hsla()
                            })
                            .hover(|s| s.bg(p.row_hover.to_hsla()))
                            .cursor_pointer()
                            .tooltip_text("Click to copy JSON Pointer")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                ui::copy_text(copy_path.clone(), cx);
                                this.copied_path_idx = Some(idx);
                                cx.notify();
                                cx.spawn(async move |this, cx| {
                                    cx.background_executor()
                                        .timer(Duration::from_millis(1500))
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        if this.copied_path_idx == Some(idx) {
                                            this.copied_path_idx = None;
                                            cx.notify();
                                        }
                                    });
                                })
                                .detach();
                            }))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(14.0))
                                    .font_family(mono.clone())
                                    .font_weight(FontWeight::BOLD)
                                    .text_size(px(typography::H3))
                                    .text_color(tone.to_hsla())
                                    .child(glyph),
                            )
                            .child(ui::code(change.path.clone(), &p, cx))
                            .when(has_detail, |d| {
                                d.child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .font_family(mono.clone())
                                        .text_size(px(typography::H3))
                                        .text_color(p.muted.to_hsla())
                                        .child(SharedString::from(detail_text)),
                                )
                            })
                            .when(copied_this, |d| d.child(ui::pill("Copied", p.q_ok, &p))),
                    );
                }
                let mut paths = div()
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .child(ui::h3(format!("Changed paths ({})", c.total_changes), &p))
                    .child(paths_list);
                if c.total_changes > c.changes.len() {
                    paths = paths.child(ui::muted(
                        format!(
                            "Showing first {} of {} changed paths",
                            c.changes.len(),
                            c.total_changes
                        ),
                        &p,
                    ));
                }
                result_block = result_block.child(paths);
            }
            body = body.child(fade_in(
                result_block,
                SharedString::from(format!("cmp-outcome-{}", self.outcome_seq)),
                motion::CONTENT_SWAP_MS,
            ));
        } else if !self.pending && self.error.is_empty() {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(space::SM))
                    .text_center()
                    .p(px(space::XXL))
                    .rounded(px(radii::CARD))
                    .border_1()
                    .border_color(p.line_subtle.to_hsla())
                    .bg(p.panel.to_hsla())
                    .child(ui::icon(IconName::GitCompare, 22.0, p.muted))
                    .child(ui::muted(
                        if both_chosen {
                            "Ready to compare A and B."
                        } else {
                            "Choose captures or Custom JSON for A and B, then click Compare."
                        },
                        &p,
                    )),
            );
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record(body: &str, status: u16) -> Value {
        json!({
            "id": "a", "url": "https://api.example.com/v1/items", "method": "GET", "state": "complete",
            "request": { "headers": [["Accept", "application/json"]], "body": "" },
            "response": { "statusCode": status, "headers": [["Content-Type", "application/json"], ["X-Request-Id", "r1"]], "body": body }
        })
    }

    #[test]
    fn capture_map_flattens_status_headers_and_body() {
        let map = capture_map(
            &record(r#"{"a":1,"b":[true,"x"]}"#, 200),
            &CompareOptions::default(),
        );
        assert_eq!(
            map.get("/response/statusCode").map(String::as_str),
            Some("200")
        );
        assert_eq!(
            map.get("/response/headers/x-request-id/0")
                .map(String::as_str),
            Some("r1")
        );
        assert_eq!(map.get("/response/body/a").map(String::as_str), Some("1"));
        assert_eq!(
            map.get("/response/body/b/1").map(String::as_str),
            Some("\"x\"")
        );
    }

    #[test]
    fn ignore_by_key_pointer_and_dotted_path() {
        let left = record(r#"{"id":1,"data":{"ts":5,"v":1}}"#, 200);
        let right = record(r#"{"id":2,"data":{"ts":6,"v":1}}"#, 200);
        let base = CompareOptions::default();
        assert_eq!(compare_captures(&left, &right, &base).total_changes, 2);
        for ignore in ["id", "/response/body/id"] {
            let opts = CompareOptions {
                ignore_fields: vec![ignore.into(), "response.body.data.ts".into()],
                ..base.clone()
            };
            let result = compare_captures(&left, &right, &opts);
            assert_eq!(
                result.total_changes, 0,
                "ignore {ignore}: {:?}",
                result.changes
            );
        }
        let headers = CompareOptions {
            ignore_fields: vec!["X-REQUEST-ID".into()],
            ..base
        };
        let mut changed = right.clone();
        changed["response"]["headers"][1][1] = json!("r2");
        assert_eq!(
            compare_captures(&left, &changed, &headers).total_changes,
            2,
            "header names compare lower-cased only"
        );
    }

    #[test]
    fn changes_report_only_in_sides_and_incomplete_warning() {
        let left = record(r#"{"a":1}"#, 200);
        let mut right = record(r#"{"b":1}"#, 500);
        right["state"] = json!("streaming");
        let result = compare_captures(&left, &right, &CompareOptions::default());
        assert_eq!(result.total_changes, 3);
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.path == "/response/body/a" && c.after.is_none())
        );
        assert!(
            result
                .changes
                .iter()
                .any(|c| c.path == "/response/body/b" && c.before.is_none())
        );
        assert!(result.incomplete && !result.warnings.is_empty());
    }

    #[test]
    fn events_are_keyed_by_sequence_or_id() {
        let mk = |data: &str, id: &str, seq: u64| json!({"state":"complete","events":[{"sequence":seq,"id":id,"data":data}]});
        let opts = CompareOptions {
            section: CompareSection::Events,
            ..Default::default()
        };
        let a = mk(r#"{"t":"x"}"#, "e1", 0);
        let b = mk(r#"{"t":"y"}"#, "e1", 7);
        let by_seq = compare_captures(&a, &b, &opts);
        assert!(
            by_seq
                .changes
                .iter()
                .any(|c| c.path.starts_with("/events/0/0"))
        );
        let by_id = compare_captures(
            &a,
            &b,
            &CompareOptions {
                event_key: EventKey::Id,
                ..opts
            },
        );
        assert_eq!(
            by_id.changes,
            vec![Change {
                path: "/events/e1/0/data/t".into(),
                before: Some("\"x\"".into()),
                after: Some("\"y\"".into())
            }]
        );
    }

    #[test]
    fn path_segments_accepts_jsonpath_and_pointer() {
        assert_eq!(
            path_segments("$.data.flights[0]"),
            vec!["data", "flights", "0"]
        );
        assert_eq!(path_segments("/data/a~1b/0"), vec!["data", "a/b", "0"]);
        assert_eq!(path_segments("data['k.x']"), vec!["data", "k.x"]);
        assert!(path_segments("  ").is_empty());
        assert_eq!(
            select_text(
                r#"{"data":{"flights":[{"id":3}]}}"#,
                &path_segments("$.data.flights[0]")
            )
            .as_deref(),
            Some(r#"{"id":3}"#)
        );
    }

    #[test]
    fn comparison_text_sorts_keys_and_patch_parses() {
        let opts = CompareOptions::default();
        let text = comparison_text(&record(r#"{"z":1,"a":{"y":2,"b":3}}"#, 200), &opts);
        let a_at = text.find("\"a\"").unwrap();
        let z_at = text.find("\"z\"").unwrap();
        assert!(a_at < z_at, "keys sorted: {text}");
        let outcome = run_comparison(
            &record(r#"{"a":1}"#, 200),
            &record(r#"{"a":2}"#, 200),
            &opts,
            ("A", "B"),
        );
        assert!(outcome.patch.starts_with("--- A.json\n+++ B.json\n"));
        let files = diff_files(&outcome.patch).expect("patch parses");
        assert_eq!(files.len(), 1);
        let same = run_comparison(
            &record(r#"{"a":1}"#, 200),
            &record(r#"{"a":1}"#, 200),
            &opts,
            ("A", "B"),
        );
        assert!(same.patch.is_empty() && diff_files(&same.patch).unwrap().is_empty());
    }

    #[test]
    fn custom_json_compares_bodies_with_focus_path() {
        let capture = record(r#"{"data":{"items":[1,2]},"meta":1}"#, 200);
        let custom = json!({ "custom": r#"{"data":{"items":[1,3]},"meta":9}"# });
        let opts = CompareOptions {
            focus_path: "$.data".into(),
            ..Default::default()
        };
        let outcome = run_comparison(&capture, &custom, &opts, ("A", "B"));
        assert_eq!(outcome.comparison.total_changes, 1);
        assert_eq!(outcome.comparison.changes[0].path, "/body/items/1");
        let missing = body_record(&capture, CompareSection::Response, "$.nope");
        assert_eq!(missing["response"]["body"], json!("\"(path not found)\""));
    }

    #[test]
    fn parse_ignore_list_splits_commas_and_lines() {
        assert_eq!(parse_ignore_list("a, b\n\n c ,"), vec!["a", "b", "c"]);
    }

    #[test]
    fn format_json_keeps_order() {
        assert_eq!(
            format_json(r#"{"b":1,"a":[]}"#).unwrap(),
            "{\n  \"b\": 1,\n  \"a\": []\n}"
        );
        assert!(format_json("{").is_err());
    }
}
