//! Tools ▸ Testing and Setup (`TestingTools.tsx`, `LabPanel.tsx`, `CodecPanel.tsx`,
//! `replay-body.mjs`, `capture-tools.mjs` `redactCapture`, spec §3.E): Replay (one edited
//! request or an ordered batch of up to 20), Create mock, Share (redaction preview + export),
//! Scenarios, Workspaces and Codecs. Compare lives in [`super::compare_diff`].
//!
//! Every mutation goes through the engine (`replay`, `save_traffic_tools`, `save_scenarios`,
//! `workspaces_*`, `save_codecs`, `set_codec_key`), which validates and persists. Codec keys
//! are session-only and never written to disk. The engine's codec formats are `base64`,
//! `aes-cbc`, `aes-ctr` and `custom-js` (`validate_codecs`); there is no AES-GCM format.

use std::collections::HashMap;
use std::future::Future;

use crate::zoom::px;
use chrono::{DateTime, Local, Utc};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, InputEvent, InputState};
use gpui_kit::component::list::ListState;
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _, Size};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use serde_json::{Map, Value, json};
use streamglass_core::{CaptureRecord, CodecProfile, MapLocalRule, ScenarioConfig};
use streamglass_platform::workspaces::WorkspaceList;

use super::compare_diff::{child_path, ignored};
use super::tools_window::tool_empty_card;
use super::ui;
use crate::bridge::{ExportKind, ToolId};
use crate::components::TooltipText as _;
use crate::components::motion::fade_slide_down;
use crate::components::text_field;
use crate::components::{self, MethodListDelegate, SelectOption, editor_support};
use crate::theme::{Color, StreamglassPalette, metrics, motion, radii, space, typography};

/// Captures one batch replay may send (`MAX_REPLAY`).
pub const MAX_REPLAY: usize = 20;
/// Replay body limit (`replay-body.mjs`).
pub const REPLAY_BODY_LIMIT: usize = 8 * 1024 * 1024;
/// Text redacted per field before it is omitted (`SOURCE_BUDGET`).
pub const REDACTION_BUDGET: usize = 4 * 1024 * 1024;
/// Names always redacted (`capture-tools.mjs` `sensitive`).
pub const SENSITIVE_FIELDS: [&str; 11] = [
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "password",
    "token",
    "access_token",
    "refresh_token",
    "secret",
    "api_key",
    "x-api-key",
];
/// Checkboxes shown by default in Share ▸ Redact (`defaultRedactFields`).
pub const DEFAULT_REDACT_FIELDS: [&str; 9] = [
    "authorization",
    "cookie",
    "set-cookie",
    "password",
    "token",
    "access_token",
    "refresh_token",
    "secret",
    "api_key",
];
pub const REDACTED: &str = "[REDACTED]";

/// Scenario templates: action key, title, hint.
pub const SCENARIO_TEMPLATES: [(&str, &str, &str); 4] = [
    (
        "disconnect-after",
        "Disconnect after N events",
        "Test reconnect handling",
    ),
    (
        "delay-events",
        "Delay data events",
        "Simulate a slow stream",
    ),
    (
        "http-error-once",
        "HTTP error once then normal",
        "Fail the first match, then pass through",
    ),
    (
        "context-only",
        "Context events only",
        "Skip the rest of the stream",
    ),
];
pub const CODEC_KINDS: [&str; 4] = ["base64", "aes-cbc", "aes-ctr", "custom-js"];
pub const CODEC_COMPRESSIONS: [&str; 2] = ["none", "gzip"];
pub const CODEC_KEY_FORMATS: [&str; 2] = ["base64", "native64"];

/// Events the Tools window reacts to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestingEvent {
    /// "Compare with original" after a replay.
    Compare { left: String, right: String },
    /// "Open in Map Local" after Create mock.
    OpenTool(ToolId),
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

/// Standard base64 decoding (padding optional, whitespace ignored).
pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    fn value(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    }
    let clean: Vec<u8> = text.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let data = clean
        .strip_suffix(b"==")
        .or_else(|| clean.strip_suffix(b"="))
        .unwrap_or(&clean);
    if data.len() % 4 == 1 {
        return Err("Invalid base64".into());
    }
    let mut out = Vec::with_capacity(data.len() / 4 * 3 + 2);
    for chunk in data.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= value(c).ok_or("Invalid base64")? << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Ok(out)
}

/// `encodeReplayText`.
pub fn encode_replay_text(text: &str) -> Result<String, String> {
    if text.len() > REPLAY_BODY_LIMIT {
        return Err("Request body exceeds 8 MiB".into());
    }
    Ok(ui::base64_encode(text.as_bytes()))
}

/// `decodeReplayText`: strict UTF-8.
pub fn decode_replay_text(base64: &str) -> Result<String, String> {
    let bytes = base64_decode(base64)?;
    if bytes.len() > REPLAY_BODY_LIMIT {
        return Err("Request body exceeds 8 MiB".into());
    }
    String::from_utf8(bytes).map_err(|_| "The body is not UTF-8 text".into())
}

/// `replayHeaders`: edited text is uncompressed, so drop encoding/length headers.
pub fn replay_headers(headers: Vec<(String, String)>, text_changed: bool) -> Vec<(String, String)> {
    if !text_changed {
        return headers;
    }
    headers
        .into_iter()
        .filter(|(name, _)| {
            !matches!(
                name.to_lowercase().as_str(),
                "content-encoding" | "content-length" | "transfer-encoding"
            )
        })
        .collect()
}

/// The editable replay request of one capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayDraft {
    pub method: String,
    pub url: String,
    pub headers: String,
    pub body_base64: String,
    /// UTF-8 text of the body, when it is text.
    pub text: Option<String>,
    pub encrypted: bool,
    pub body_unavailable: bool,
}

pub fn replay_draft(record: &CaptureRecord) -> ReplayDraft {
    let request = record.request.as_ref();
    let headers = request.map(|r| r.headers.clone()).unwrap_or_default();
    let body_base64 = request
        .map(|r| {
            if r.body_base64.is_empty() {
                ui::base64_encode(r.body.as_bytes())
            } else {
                r.body_base64.clone()
            }
        })
        .unwrap_or_default();
    ReplayDraft {
        method: request
            .and_then(|r| r.method.clone())
            .unwrap_or_else(|| record.method.clone()),
        url: request
            .and_then(|r| r.url.clone())
            .unwrap_or_else(|| record.url.clone()),
        headers: ui::header_lines(&headers),
        text: decode_replay_text(&body_base64).ok(),
        body_base64,
        encrypted: record.is_encrypted.unwrap_or(false) || record.kind == "tunnel",
        body_unavailable: request.and_then(|r| r.body_unavailable).unwrap_or(false),
    }
}

/// `UiBackendBridge::replay` payload (`ReplayRequestInput`).
pub fn replay_payload(
    method: &str,
    url: &str,
    headers_text: &str,
    body_base64: String,
    text_changed: bool,
) -> Value {
    let method = method.trim().to_uppercase();
    json!({
        "url": url.trim(),
        "method": if method.is_empty() { "GET".to_string() } else { method },
        "headers": replay_headers(ui::parse_header_lines(headers_text), text_changed),
        "bodyBase64": body_base64,
    })
}

fn skip_redaction_key(key: &str) -> bool {
    let key = key.to_lowercase();
    [
        "base64", "raw", "log", "bytes", "preview", "decoded", "payload", "wire", "hex",
    ]
    .iter()
    .any(|s| key.contains(s))
}

/// Redact a URL: credentials, sensitive query values and the fragment. `None` when invalid.
pub fn redact_url(value: &str, names: &[String]) -> Option<String> {
    let (scheme, rest) = value.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return None;
    }
    let rest = rest.split('#').next().unwrap_or_default();
    let (authority, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    let authority = match authority.rsplit_once('@') {
        Some((user, host)) if user.contains(':') => format!("{REDACTED}:{REDACTED}@{host}"),
        Some((_, host)) => format!("{REDACTED}@{host}"),
        None => authority.to_string(),
    };
    if authority.is_empty() || authority.ends_with('@') {
        return None;
    }
    let (path, query) = tail
        .split_once('?')
        .map_or((tail, None), |(p, q)| (p, Some(q)));
    let mut out = format!(
        "{scheme}://{authority}{}",
        if path.is_empty() { "/" } else { path }
    );
    if let Some(query) = query {
        let pairs: Vec<String> = query
            .split('&')
            .map(|pair| {
                let key = pair.split('=').next().unwrap_or_default();
                if names.contains(&key.to_lowercase()) {
                    format!("{key}={REDACTED}")
                } else {
                    pair.to_string()
                }
            })
            .collect();
        out.push('?');
        out.push_str(&pairs.join("&"));
    }
    Some(out)
}

fn redact_json(value: &mut Value, path: &str, names: &[String]) {
    match value {
        Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                let next = child_path(path, key);
                if ignored(names, &key.to_lowercase(), &next.to_lowercase()) {
                    *child = Value::String(REDACTED.into());
                } else {
                    redact_json(child, &next, names);
                }
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter_mut().enumerate() {
                redact_json(child, &child_path(path, &index.to_string()), names);
            }
        }
        _ => {}
    }
}

/// `redactCapture`: a sanitized copy of a serialized capture with `redactionWarnings`.
/// Bodies must be JSON (re-serialized compactly) or they are omitted.
pub fn redact_capture(record: &Value, fields: &[String]) -> Value {
    let names: Vec<String> = SENSITIVE_FIELDS
        .iter()
        .map(|s| s.to_string())
        .chain(fields.iter().map(|f| f.to_lowercase()))
        .collect();
    let mut warnings: Vec<&'static str> = Vec::new();
    let mut warn = |w: &'static str, list: &mut Vec<&'static str>| {
        if !list.contains(&w) {
            list.push(w);
        }
    };

    fn redact_headers(content: &Value, names: &[String]) -> Value {
        let hide = |name: &str| names.contains(&name.to_lowercase());
        match content {
            Value::Array(pairs) => Value::Array(
                pairs
                    .iter()
                    .map(|pair| match pair.as_array().map(|p| p.as_slice()) {
                        Some([name, _]) if name.as_str().is_some_and(hide) => {
                            json!([name, REDACTED])
                        }
                        _ => pair.clone(),
                    })
                    .collect(),
            ),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), if hide(k) { json!(REDACTED) } else { v.clone() }))
                    .collect(),
            ),
            other => other.clone(),
        }
    }

    fn walk(
        value: &Value,
        key: &str,
        names: &[String],
        warnings: &mut Vec<&'static str>,
        warn: &mut dyn FnMut(&'static str, &mut Vec<&'static str>),
    ) -> Value {
        if names.contains(&key.to_lowercase()) {
            return json!(REDACTED);
        }
        match value {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| walk(item, "", names, warnings, warn))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = Map::new();
                for (field, content) in map {
                    if skip_redaction_key(field) {
                        continue;
                    }
                    let redacted = if field == "headers" {
                        redact_headers(content, names)
                    } else if field.eq_ignore_ascii_case("url") {
                        match content.as_str() {
                            Some(url) => match redact_url(url, names) {
                                Some(url) => json!(url),
                                None => {
                                    warn("An invalid URL was omitted.", warnings);
                                    json!("[URL OMITTED]")
                                }
                            },
                            None => content.clone(),
                        }
                    } else if field == "body" || (field == "data" && content.is_string()) {
                        let text = content
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| content.to_string());
                        if text.len() > REDACTION_BUDGET {
                            warn(
                                "Content exceeding the 4 MiB redaction budget was omitted.",
                                warnings,
                            );
                            json!("[LARGE CONTENT OMITTED]")
                        } else {
                            match serde_json::from_str::<Value>(&text) {
                                Ok(mut parsed) => {
                                    redact_json(&mut parsed, "", names);
                                    json!(parsed.to_string())
                                }
                                Err(_) => {
                                    warn(
                                        "Non-JSON or malformed content was omitted because field redaction cannot be guaranteed.",
                                        warnings,
                                    );
                                    json!("[NON-JSON CONTENT OMITTED]")
                                }
                            }
                        }
                    } else {
                        walk(content, field, names, warnings, warn)
                    };
                    out.insert(field.clone(), redacted);
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    let mut sanitized = walk(record, "", &names, &mut warnings, &mut warn);
    if let Value::Object(map) = &mut sanitized {
        map.insert("redactionWarnings".into(), json!(warnings));
    }
    sanitized
}

pub fn behavior_label(action: &str) -> &str {
    match action {
        "context-only" => "Context events only",
        "disconnect-after" => "Disconnect after N events",
        "delay-events" => "Delay data events",
        "http-error-once" => "HTTP error once, then normal",
        other => other,
    }
}

/// `freshScenario`: added disabled, matching everything until edited.
pub fn fresh_scenario(action: &str) -> ScenarioConfig {
    let title = SCENARIO_TEMPLATES
        .iter()
        .find(|t| t.0 == action)
        .map(|t| t.1)
        .unwrap_or(action);
    ScenarioConfig {
        id: ui::fresh_id("scenario"),
        name: title.to_string(),
        pattern: "*".into(),
        method: "*".into(),
        enabled: false,
        action: action.to_string(),
        event_count: 3,
        delay_ms: 1000,
        status_code: 500,
    }
}

pub fn new_codec() -> CodecProfile {
    CodecProfile {
        id: ui::fresh_id("codec"),
        name: "New codec".into(),
        enabled: true,
        pattern: "*".into(),
        bundle_id: None,
        kind: "base64".into(),
        compression: "none".into(),
        key_format: "base64".into(),
        decode_source: None,
        encode_source: None,
        allow_editing: false,
    }
}

/// Insert or replace a codec by id, keeping order.
pub fn upsert_codec(codecs: &[CodecProfile], codec: CodecProfile) -> Vec<CodecProfile> {
    let mut out = codecs.to_vec();
    match out.iter_mut().find(|c| c.id == codec.id) {
        Some(slot) => *slot = codec,
        None => out.push(codec),
    }
    out
}

/// The disabled Map Local rule Create mock adds (engine-built fixture, renamed).
pub fn mock_rule(mut fixture: MapLocalRule, name: &str) -> MapLocalRule {
    fixture.id = ui::fresh_id("mock");
    fixture.enabled = false;
    if !name.trim().is_empty() {
        fixture.name = name.trim().to_string();
    }
    fixture
}

/// Response preview shown under Create mock (`Status 200 · 7 headers · 66 ms` + body).
#[derive(Debug, Clone, PartialEq)]
pub struct MockPreview {
    pub status: Option<u16>,
    pub headers: usize,
    pub duration_ms: Option<f64>,
    pub body: String,
}

/// Characters of the response body the preview renders.
pub const MOCK_PREVIEW_CHARS: usize = 6000;

/// Pretty-print JSON bodies, pass anything else through, and cap the length.
pub fn preview_body(raw: &str) -> String {
    let text = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| raw.to_string());
    if text.chars().count() > MOCK_PREVIEW_CHARS {
        let mut cut: String = text.chars().take(MOCK_PREVIEW_CHARS).collect();
        cut.push('…');
        cut
    } else {
        text
    }
}

pub fn mock_preview(record: &CaptureRecord) -> MockPreview {
    let response = record.response.as_ref();
    MockPreview {
        status: record.status_code.or(response.and_then(|r| r.status_code)),
        headers: response.map(|r| r.headers.len()).unwrap_or(0),
        duration_ms: record.duration_ms,
        body: preview_body(response.map(|r| r.body.as_str()).unwrap_or("")),
    }
}

/// `Status 200 · 7 headers · 66 ms`.
pub fn mock_preview_summary(preview: &MockPreview) -> String {
    let mut parts = vec![format!(
        "Status {}",
        preview
            .status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "—".into())
    )];
    parts.push(format!(
        "{} header{}",
        preview.headers,
        if preview.headers == 1 { "" } else { "s" }
    ));
    if let Some(ms) = preview.duration_ms {
        parts.push(crate::state::format_duration(ms));
    }
    parts.join(" · ")
}

/// Non-empty `Name: value` lines in the headers editor (the disclosure's count).
pub fn header_line_count(text: &str) -> usize {
    text.lines().filter(|l| !l.trim().is_empty()).count()
}

/// Per-capture editable replay state paired with the original capture baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayEditState {
    pub baseline: ReplayDraft,
    pub method: String,
    pub url: String,
    pub headers: String,
    /// Editor text for the active `base64_mode`.
    pub body: String,
    pub base64_mode: bool,
}

impl ReplayEditState {
    /// Initialize an editable replay state from a capture baseline.
    #[must_use]
    pub fn from_draft(baseline: ReplayDraft) -> Self {
        let base64_mode = baseline.text.is_none();
        let body = baseline
            .text
            .clone()
            .unwrap_or_else(|| baseline.body_base64.clone());
        Self {
            method: baseline.method.clone(),
            url: baseline.url.clone(),
            headers: baseline.headers.clone(),
            body,
            base64_mode,
            baseline,
        }
    }

    /// Whether the body differs from the original capture.
    #[must_use]
    pub fn body_changed(&self) -> bool {
        if self.base64_mode {
            self.body.trim() != self.baseline.body_base64
        } else {
            self.baseline.text.as_deref() != Some(self.body.as_str())
        }
    }

    /// Whether any editable field differs from the original capture.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.method.trim() != self.baseline.method.trim()
            || self.url.trim() != self.baseline.url.trim()
            || self.headers != self.baseline.headers
            || self.body_changed()
    }
}

/// Validate the numeric parameter for a scenario action against engine limits.
pub fn validate_scenario_number(action: &str, raw: &str) -> Result<Option<u64>, &'static str> {
    let trimmed = raw.trim();
    match action {
        "disconnect-after" => {
            let n = trimmed
                .parse::<u64>()
                .map_err(|_| "Enter a whole number of events (1 or more).")?;
            if n < 1 {
                return Err("Enter a whole number of events (1 or more).");
            }
            Ok(Some(n))
        }
        "delay-events" => {
            let n = trimmed
                .parse::<u64>()
                .map_err(|_| "Enter a delay from 0 to 60000 ms.")?;
            if n > 60_000 {
                return Err("Enter a delay from 0 to 60000 ms.");
            }
            Ok(Some(n))
        }
        "http-error-once" => {
            let n = trimmed
                .parse::<u64>()
                .map_err(|_| "Enter an HTTP status from 400 to 599.")?;
            if !(400..=599).contains(&n) {
                return Err("Enter an HTTP status from 400 to 599.");
            }
            Ok(Some(n))
        }
        _ => Ok(None),
    }
}

/// Format an RFC 3339 workspace timestamp in local time (e.g. `"Updated 3 h ago"`).
#[must_use]
pub fn format_workspace_time(raw: &str, now: DateTime<Utc>) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(raw) else {
        return raw.to_string();
    };
    let utc = parsed.with_timezone(&Utc);
    let secs = (now - utc).num_seconds();
    if (0..60).contains(&secs) {
        return "Updated just now".into();
    }
    if (60..3600).contains(&secs) {
        return format!("Updated {} m ago", secs / 60);
    }
    if (3600..86_400).contains(&secs) {
        return format!("Updated {} h ago", secs / 3600);
    }
    let local = utc.with_timezone(&Local);
    local.format("Updated %-d %b, %H:%M").to_string()
}

/// Label used by the Create mock and Share capture dropdowns.
#[must_use]
pub fn capture_option_label(method: &str, status: Option<u16>, url: &str) -> SharedString {
    let status_text = status.map(|s| s.to_string()).unwrap_or_else(|| "—".into());
    format!("{method} {status_text} {url}").into()
}

/// Line-number gutter text for `count` lines (`1\n2\n…`).
pub fn line_gutter(count: usize) -> String {
    (1..=count.max(1))
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Standard destructive delete confirmation anchored to the current window.
fn confirm_delete(
    title: &str,
    detail: Option<&str>,
    window: &mut Window,
    cx: &mut App,
) -> impl Future<Output = bool> + 'static {
    components::confirm_in_window(title, detail, "Delete", true, window, cx)
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

/// Tinted status row (`glyph + message`); callers append a dismiss button when needed.
fn tone_banner(
    glyph: IconName,
    tone: Color,
    text: impl Into<SharedString>,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(space::MD))
        .p(px(space::MD))
        .rounded(px(radii::CALLOUT))
        .border_1()
        .border_color(tone.mix(p.line, 45.0).to_hsla())
        .bg(tone.mix(p.bg, 10.0).to_hsla())
        .text_size(px(typography::TOOLBAR_LABEL))
        .child(
            div()
                .flex_none()
                .child(ui::icon(glyph, metrics::ICON_MD, tone)),
        )
        .child(div().flex_1().min_w(px(0.0)).child(text.into()))
}

/// Bordered, rounded row used by list items (workspaces, codecs).
fn list_row(active: bool, p: &StreamglassPalette) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(space::MD))
        .px(px(space::MD))
        .py(px(space::SM))
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(if active {
            p.accent.mix(p.line, 45.0).to_hsla()
        } else {
            p.line.to_hsla()
        })
        .bg(p.panel.to_hsla())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplayResult {
    source: String,
    label: String,
    result: Result<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    Replay,
    Mock,
    Share,
}

pub struct TestingToolsPanel {
    tool: ToolId,
    busy: bool,
    hydrating: bool,
    external_footer: bool,
    error: String,
    notice: String,
    query: Entity<InputState>,
    // replay
    replay_ids: Vec<String>,
    replay_drafts: HashMap<String, ReplayEditState>,
    active_replay_id: Option<String>,
    r_method: Entity<InputState>,
    r_method_list: Entity<ListState<MethodListDelegate>>,
    r_url: Entity<InputState>,
    r_headers: Entity<EditorState>,
    r_body: Entity<EditorState>,
    base64_mode: bool,
    headers_open: bool,
    pick_errors: bool,
    results: Vec<ReplayResult>,
    // create mock
    mock_id: Option<String>,
    mock_capture_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    mock_capture_sig: Option<(Vec<(String, Option<u16>)>, Option<String>, bool)>,
    mock_errors_only: bool,
    mock_name: Entity<InputState>,
    mock_saved: bool,
    mock_preview: Option<MockPreview>,
    mock_preview_editor: Entity<EditorState>,
    // share
    share_id: Option<String>,
    share_capture_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    share_capture_sig: Option<(Vec<(String, Option<u16>)>, Option<String>, bool)>,
    share_errors_only: bool,
    share_fields: Vec<String>,
    share_checked: Vec<String>,
    new_field: Entity<InputState>,
    share_record: Option<Value>,
    share_preview_editor: Entity<EditorState>,
    // scenarios
    scenarios: Vec<ScenarioConfig>,
    scenarios_baseline: Vec<ScenarioConfig>,
    open_scenario: Option<String>,
    sc_name: Entity<InputState>,
    sc_pattern: Entity<InputState>,
    sc_method: Entity<InputState>,
    sc_method_list: Entity<ListState<MethodListDelegate>>,
    sc_behavior_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    sc_number: Entity<InputState>,
    sc_number_error: Option<&'static str>,
    // workspaces
    workspaces: WorkspaceList,
    workspace_name: Entity<InputState>,
    renaming: Option<String>,
    rename: Entity<InputState>,
    // codecs
    codecs: Vec<CodecProfile>,
    codec: Option<CodecProfile>,
    codec_baseline: Option<CodecProfile>,
    codec_key_dirty: bool,
    c_name: Entity<InputState>,
    c_pattern: Entity<InputState>,
    c_bundle: Entity<InputState>,
    c_kind_state: Entity<SelectState<SearchableVec<SelectOption>>>,
    c_decode: Entity<EditorState>,
    c_encode: Entity<EditorState>,
    c_key: Entity<InputState>,
    picker_scroll: ScrollHandle,
    parent_scroll: Option<ScrollHandle>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TestingEvent> for TestingToolsPanel {}

impl TestingToolsPanel {
    pub fn new(
        tool: ToolId,
        selected: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let code_editor = |language: Option<&'static str>,
                           placeholder: &'static str,
                           window: &mut Window,
                           cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut state = EditorState::new(window, cx)
                    .line_number(true)
                    .searchable(true)
                    .replaceable(true)
                    .soft_wrap(true)
                    .scroll_bounce(false)
                    .scroll_beyond_last_line(Some(0))
                    .context_menu(true)
                    .placeholder(placeholder);
                if let Some(lang) = language {
                    state = state.language(lang);
                }
                state
            })
        };
        let readonly_editor =
            |language: Option<&'static str>, window: &mut Window, cx: &mut Context<Self>| {
                cx.new(|cx| {
                    let mut state = EditorState::new(window, cx)
                        .line_number(true)
                        .searchable(true)
                        .soft_wrap(true)
                        .scroll_bounce(false)
                        .scroll_beyond_last_line(Some(0))
                        .context_menu(true);
                    if let Some(lang) = language {
                        state = state.language(lang);
                    }
                    state
                })
            };
        let js = |window: &mut Window, cx: &mut Context<Self>| {
            code_editor(
                Some("javascript"),
                "(body, headers, context) => text",
                window,
                cx,
            )
        };
        let query = ui::input(window, cx, "Search captures", "");
        let r_method = ui::input(window, cx, "GET", "");
        let r_method_list = components::method_list_state(&r_method, window, cx);
        let r_url = ui::input(window, cx, "https://api.example.com/path", "");
        let r_headers = code_editor(None, "Content-Type: application/json", window, cx);
        let r_body = code_editor(Some("json"), "Request body", window, cx);
        let mock_capture_state = components::select_state(Vec::new(), None, true, window, cx);
        let share_capture_state = components::select_state(Vec::new(), None, true, window, cx);
        let sc_name = ui::input(window, cx, "Name", "");
        let sc_pattern = ui::input(window, cx, "*", "");
        let sc_method = ui::input(window, cx, components::METHOD_ANY_LABEL, "");
        let sc_method_list = components::method_list_state(&sc_method, window, cx);
        let sc_behavior_options = SCENARIO_TEMPLATES
            .iter()
            .map(|(key, ..)| SelectOption::new(behavior_label(key), *key))
            .collect();
        let sc_behavior_state =
            components::select_state(sc_behavior_options, None, false, window, cx);
        let sc_number = ui::input(window, cx, "", "");
        let new_field = ui::input(window, cx, "Field name", "");
        let workspace_name = ui::input(window, cx, "Workspace name", "");
        let c_name = ui::input(window, cx, "Name", "");
        let c_pattern = ui::input(window, cx, "*", "");
        let c_bundle = ui::input(window, cx, "com.example.app", "");
        let c_kind_options = CODEC_KINDS
            .iter()
            .map(|kind| SelectOption::new(*kind, *kind))
            .collect();
        let c_kind_state = components::select_state(c_kind_options, None, false, window, cx);
        let c_decode = js(window, cx);
        let c_encode = js(window, cx);
        let c_key = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Session key (empty clears)")
                .masked(true)
        });
        let mut subs = vec![
            // The Save button's enabled state follows the typed name.
            cx.subscribe(&workspace_name, |_: &mut Self, _, _: &InputEvent, cx| {
                cx.notify()
            }),
            cx.subscribe(&query, |_: &mut Self, _, _: &InputEvent, cx| cx.notify()),
            cx.observe(&crate::store(cx), |_: &mut Self, _, cx| cx.notify()),
            cx.subscribe_in(
                &new_field,
                window,
                |this: &mut Self, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.add_share_field(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &mock_capture_state,
                window,
                |this: &mut Self,
                 _,
                 event: &SelectEvent<SearchableVec<SelectOption>>,
                 window,
                 cx| {
                    if this.hydrating {
                        return;
                    }
                    if let SelectEvent::Confirm(Some(id)) = event {
                        this.apply_pick(Pick::Mock, id.clone(), window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &share_capture_state,
                window,
                |this: &mut Self,
                 _,
                 event: &SelectEvent<SearchableVec<SelectOption>>,
                 window,
                 cx| {
                    if this.hydrating {
                        return;
                    }
                    if let SelectEvent::Confirm(Some(id)) = event {
                        this.apply_pick(Pick::Share, id.clone(), window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &sc_behavior_state,
                window,
                |this: &mut Self,
                 _,
                 event: &SelectEvent<SearchableVec<SelectOption>>,
                 window,
                 cx| {
                    if this.hydrating {
                        return;
                    }
                    if let SelectEvent::Confirm(Some(action)) = event
                        && let Some(id) = this.open_scenario.clone()
                    {
                        this.notice.clear();
                        this.scenarios
                            .iter_mut()
                            .filter(|r| r.id == id)
                            .for_each(|r| r.action = action.clone());
                        this.open_scenario(Some(id), window, cx);
                    }
                },
            ),
            cx.subscribe(
                &c_kind_state,
                |this: &mut Self, _, event: &SelectEvent<SearchableVec<SelectOption>>, cx| {
                    if this.hydrating {
                        return;
                    }
                    if let SelectEvent::Confirm(Some(kind)) = event
                        && let Some(codec) = this.codec.as_mut()
                    {
                        codec.kind = kind.clone();
                        this.notice.clear();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe(&c_key, |this: &mut Self, _, event: &InputEvent, cx| {
                if !this.hydrating && matches!(event, InputEvent::Change) {
                    this.codec_key_dirty = !ui::value_of(&this.c_key, cx).is_empty();
                    cx.notify();
                }
            }),
        ];
        for state in [&r_method, &r_url] {
            subs.push(
                cx.subscribe(state, |this: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.sync_active_replay_draft(cx);
                    }
                }),
            );
        }
        for editor in [&r_headers, &r_body] {
            subs.push(
                cx.subscribe(editor, |this: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.sync_active_replay_draft(cx);
                    }
                }),
            );
        }
        for state in [&sc_name, &sc_pattern, &sc_method, &sc_number] {
            subs.push(
                cx.subscribe(state, |this: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.sync_scenario_inputs(cx);
                    }
                }),
            );
        }
        for state in [&c_name, &c_pattern, &c_bundle] {
            subs.push(
                cx.subscribe(state, |this: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.sync_codec_inputs(cx);
                    }
                }),
            );
        }
        for editor in [&c_decode, &c_encode] {
            subs.push(
                cx.subscribe(editor, |this: &mut Self, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.sync_codec_inputs(cx);
                    }
                }),
            );
        }
        let scenarios = (*crate::store(cx).read(cx).snapshot.scenarios).clone();
        let mut this = Self {
            tool,
            busy: false,
            hydrating: false,
            external_footer: false,
            error: String::new(),
            notice: String::new(),
            query,
            replay_ids: Vec::new(),
            replay_drafts: HashMap::new(),
            active_replay_id: None,
            r_method,
            r_method_list,
            r_url,
            r_headers,
            r_body,
            base64_mode: false,
            headers_open: false,
            pick_errors: false,
            results: Vec::new(),
            mock_id: None,
            mock_capture_state,
            mock_capture_sig: None,
            mock_errors_only: false,
            mock_name: ui::input(window, cx, "Mock name", ""),
            mock_saved: false,
            mock_preview: None,
            mock_preview_editor: readonly_editor(Some("json"), window, cx),
            share_id: None,
            share_capture_state,
            share_capture_sig: None,
            share_errors_only: false,
            share_fields: DEFAULT_REDACT_FIELDS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            share_checked: DEFAULT_REDACT_FIELDS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            new_field,
            share_record: None,
            share_preview_editor: readonly_editor(Some("json"), window, cx),
            scenarios_baseline: scenarios.clone(),
            scenarios,
            open_scenario: None,
            sc_name,
            sc_pattern,
            sc_method,
            sc_method_list,
            sc_behavior_state,
            sc_number,
            sc_number_error: None,
            workspaces: WorkspaceList {
                active_id: None,
                workspaces: Vec::new(),
            },
            workspace_name,
            renaming: None,
            rename: ui::input(window, cx, "New workspace name", ""),
            codecs: Vec::new(),
            codec: None,
            codec_baseline: None,
            codec_key_dirty: false,
            c_name,
            c_pattern,
            c_bundle,
            c_kind_state,
            c_decode,
            c_encode,
            c_key,
            picker_scroll: ScrollHandle::new(),
            parent_scroll: None,
            _subscriptions: subs,
        };
        for editor in [
            &this.r_headers,
            &this.r_body,
            &this.mock_preview_editor,
            &this.share_preview_editor,
            &this.c_decode,
            &this.c_encode,
        ] {
            this._subscriptions
                .push(editor_support::observe_editor_search(editor, window, cx));
        }
        if let Some(id) = selected {
            this.use_record(id, window, cx);
        }
        this.set_tool(tool, cx);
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
        match tool {
            ToolId::Workspaces => ui::spawn_bridge(
                cx,
                |b| b.workspaces_list(),
                |this: &mut Self, r, _| match r {
                    Ok(list) => this.workspaces = list,
                    Err(e) => this.error = e,
                },
            ),
            ToolId::Codecs => ui::spawn_bridge(
                cx,
                |b| b.get_codecs(),
                |this: &mut Self, r, _| match r {
                    Ok(list) => this.codecs = list,
                    Err(e) => this.error = e,
                },
            ),
            ToolId::Scenarios if !self.scenarios_dirty() => {
                self.scenarios = (*crate::store(cx).read(cx).snapshot.scenarios).clone();
                self.scenarios_baseline = self.scenarios.clone();
            }
            _ => {}
        }
        cx.notify();
    }

    /// Route a capture in (inspector "Replay…", "Save as mock…", "Share…").
    pub fn use_record(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_active_replay_draft(cx);
        self.replay_ids = vec![id.clone()];
        self.hydrate_replay_editor(window, cx);
        if self.mock_id.as_deref() != Some(id.as_str()) {
            self.mock_id = Some(id.clone());
            self.mock_saved = false;
            self.load_mock_preview(window, cx);
        }
        if self.share_id.as_deref() != Some(id.as_str()) {
            self.share_id = Some(id);
            self.load_share(window, cx);
        }
    }

    /// Whether any scenario, codec, or replay draft has unsaved edits.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.scenarios_dirty() || self.codecs_dirty() || self.replay_dirty()
    }

    /// Drops every unsaved draft, so nothing is left to ask about after the user chose Discard.
    pub fn discard_drafts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.scenarios = self.scenarios_baseline.clone();
        self.open_scenario = None;
        self.sc_number_error = None;
        self.edit_codec(None, window, cx);
        self.replay_drafts.clear();
        self.active_replay_id = None;
        self.hydrate_replay_editor(window, cx);
        cx.notify();
    }

    /// Whether `tool` has unsaved edits (nav marker).
    #[must_use]
    pub fn is_tool_dirty(&self, tool: ToolId) -> bool {
        match tool {
            ToolId::Scenarios => self.scenarios_dirty(),
            ToolId::Codecs => self.codecs_dirty(),
            ToolId::Replay => self.replay_dirty(),
            _ => false,
        }
    }

    fn scenarios_dirty(&self) -> bool {
        self.scenarios != self.scenarios_baseline
    }

    fn codecs_dirty(&self) -> bool {
        self.codec_key_dirty
            || self
                .codec
                .as_ref()
                .is_some_and(|c| self.codec_baseline.as_ref() != Some(c))
    }

    fn replay_dirty(&self) -> bool {
        // Every kept draft counts, also for captures that are not selected right now.
        self.replay_drafts.values().any(ReplayEditState::is_dirty)
    }

    pub(super) fn is_busy(&self) -> bool {
        self.busy
    }

    /// Save scenario edits before the window closes; `false` when an invalid value blocks it.
    pub(super) fn save_scenarios_on_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.sc_number_error.is_some() {
            return false;
        }
        self.save_scenarios(cx);
        true
    }

    /// Save the open codec before the window closes, with a typed session key if there is one.
    pub(super) fn save_codec_on_close(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(codec) = self.collect_codec(cx) else {
            return false;
        };
        let key = self
            .codec_key_dirty
            .then(|| (codec.id.clone(), ui::value_of(&self.c_key, cx)));
        let next = upsert_codec(&self.codecs, codec);
        self.save_codecs_with_key(next, key, cx);
        true
    }

    fn record_label(id: &str, cx: &App) -> String {
        crate::store(cx)
            .read(cx)
            .snapshot
            .records
            .iter()
            .find(|r| r.id == id)
            .map(|r| format!("{} {}", r.method, r.url))
            .unwrap_or_else(|| id.to_string())
    }

    fn detail(id: &str, cx: &App) -> Result<CaptureRecord, String> {
        let bridge = crate::bridge(cx);
        let mut record = bridge
            .get_record_detail(id.to_string())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "That capture is no longer available.".to_string())?;
        if let Some(req) = record.request.as_mut()
            && req.has_stored_body()
            && let Ok(raw) =
                bridge.load_full_body_raw(id.to_string(), streamglass_core::BodySide::Request)
        {
            req.body_base64 = ui::base64_encode(&raw);
            req.body = streamglass_core::bytes_to_utf8_lossy(&raw);
        }
        Ok(record)
    }

    fn select_in_main(id: String, cx: &mut App) {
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

    // --- replay -------------------------------------------------------------

    fn sync_active_replay_draft(&mut self, cx: &mut Context<Self>) {
        if self.hydrating {
            return;
        }
        let Some(id) = self.active_replay_id.clone() else {
            return;
        };
        let (method, url, headers, body, base64_mode) = (
            ui::value_of(&self.r_method, cx),
            ui::value_of(&self.r_url, cx),
            self.r_headers.read(cx).value().to_string(),
            self.r_body.read(cx).value().to_string(),
            self.base64_mode,
        );
        if let Some(entry) = self.replay_drafts.get_mut(&id) {
            entry.method = method;
            entry.url = url;
            entry.headers = headers;
            entry.body = body;
            entry.base64_mode = base64_mode;
            self.notice.clear();
            cx.notify();
        }
    }

    fn active_replay_draft(&self) -> Option<&ReplayEditState> {
        self.active_replay_id
            .as_deref()
            .and_then(|id| self.replay_drafts.get(id))
    }

    fn hydrate_replay_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.results.clear();
        let [id] = self.replay_ids.as_slice() else {
            self.active_replay_id = None;
            return;
        };
        if self.active_replay_id.as_deref() == Some(id.as_str()) {
            return;
        }
        let id = id.clone();
        if !self.replay_drafts.contains_key(&id) {
            match Self::detail(&id, cx) {
                Ok(record) => {
                    self.replay_drafts.insert(
                        id.clone(),
                        ReplayEditState::from_draft(replay_draft(&record)),
                    );
                }
                Err(e) => {
                    self.error = e;
                    self.active_replay_id = None;
                    return;
                }
            }
        }
        let Some(entry) = self.replay_drafts.get(&id).cloned() else {
            return;
        };
        self.hydrating = true;
        ui::set_input(&self.r_method, entry.method, window, cx);
        ui::set_input(&self.r_url, entry.url, window, cx);
        let headers = entry.headers;
        self.r_headers
            .update(cx, |s, cx| s.set_value(headers, window, cx));
        self.base64_mode = entry.base64_mode;
        let body = entry.body;
        let base64_mode = self.base64_mode;
        self.r_body.update(cx, |s, cx| {
            let lang = if base64_mode { "text" } else { "json" };
            s.set_highlighter(lang, cx);
            s.set_value(body, window, cx);
        });
        self.active_replay_id = Some(id);
        self.hydrating = false;
    }

    fn load_mock_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mock_preview = self
            .mock_id
            .as_deref()
            .and_then(|id| Self::detail(id, cx).ok())
            .map(|record| mock_preview(&record));
        let text = self
            .mock_preview
            .as_ref()
            .map(|p| {
                if p.body.is_empty() {
                    "(empty body)".to_string()
                } else {
                    p.body.clone()
                }
            })
            .unwrap_or_default();
        let is_json = text.trim_start().starts_with('{') || text.trim_start().starts_with('[');
        self.mock_preview_editor.update(cx, |ed, cx| {
            ed.set_highlighter(if is_json { "json" } else { "text" }, cx);
            ed.set_folding(is_json, window, cx);
            ed.set_value(text, window, cx);
        });
    }

    /// A capture was chosen in a picker (row click, dropdown confirm, or "Use selected").
    fn apply_pick(&mut self, pick: Pick, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.error.clear();
        match pick {
            Pick::Replay => {
                self.sync_active_replay_draft(cx);
                if let Some(at) = self.replay_ids.iter().position(|i| *i == id) {
                    self.replay_ids.remove(at);
                    self.replay_drafts.remove(&id);
                    if self.active_replay_id.as_deref() == Some(id.as_str()) {
                        self.active_replay_id = None;
                    }
                } else if self.replay_ids.len() < MAX_REPLAY {
                    self.replay_ids.push(id);
                }
                self.hydrate_replay_editor(window, cx);
            }
            Pick::Mock => {
                if self.mock_id.as_deref() != Some(id.as_str()) {
                    self.mock_id = Some(id);
                    self.mock_saved = false;
                    self.load_mock_preview(window, cx);
                }
            }
            Pick::Share => {
                if self.share_id.as_deref() != Some(id.as_str()) {
                    self.share_id = Some(id);
                    self.load_share(window, cx);
                }
            }
        }
        cx.notify();
    }

    fn toggle_body_mode(&mut self, base64: bool, window: &mut Window, cx: &mut Context<Self>) {
        if base64 == self.base64_mode {
            return;
        }
        let current = self.r_body.read(cx).value().to_string();
        let next = if base64 {
            encode_replay_text(&current)
        } else {
            decode_replay_text(&current)
        };
        match next {
            Ok(text) => {
                self.hydrating = true;
                self.r_body.update(cx, |s, cx| {
                    s.set_highlighter(if base64 { "text" } else { "json" }, cx);
                    s.set_value(text, window, cx);
                });
                self.base64_mode = base64;
                self.hydrating = false;
                self.sync_active_replay_draft(cx);
                self.error.clear();
            }
            Err(e) => self.error = e,
        }
        cx.notify();
    }

    fn send_single(&mut self, cx: &mut Context<Self>) {
        let Some(entry) = self.active_replay_draft().cloned() else {
            return;
        };
        let draft = entry.baseline;
        let Some(source) = self.replay_ids.first().cloned() else {
            return;
        };
        let body = self.r_body.read(cx).value().to_string();
        let (body_base64, text_changed) = if self.base64_mode {
            (body.trim().to_string(), body.trim() != draft.body_base64)
        } else {
            let changed = draft.text.as_deref() != Some(body.as_str());
            match if changed {
                encode_replay_text(&body)
            } else {
                Ok(draft.body_base64.clone())
            } {
                Ok(b64) => (b64, changed),
                Err(e) => {
                    self.error = e;
                    cx.notify();
                    return;
                }
            }
        };
        let payload = replay_payload(
            &ui::value_of(&self.r_method, cx),
            &ui::value_of(&self.r_url, cx),
            &self.r_headers.read(cx).value(),
            body_base64,
            text_changed,
        );
        let label = Self::record_label(&source, cx);
        self.busy = true;
        self.error.clear();
        cx.notify();
        ui::spawn_bridge(
            cx,
            move |b| b.replay(payload),
            move |this: &mut Self, result, _| {
                this.busy = false;
                this.results = vec![ReplayResult {
                    source,
                    label,
                    result,
                }];
            },
        );
    }

    fn send_ids(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        let jobs: Vec<(String, String, Result<Value, String>)> = ids
            .into_iter()
            .map(|id| {
                let label = Self::record_label(&id, cx);
                let payload = Self::detail(&id, cx).and_then(|record| {
                    let draft = replay_draft(&record);
                    if draft.encrypted {
                        return Err("Encrypted tunnels cannot be replayed.".into());
                    }
                    if draft.body_unavailable {
                        return Err("The request body was not retained.".into());
                    }
                    Ok(replay_payload(
                        &draft.method,
                        &draft.url,
                        &draft.headers,
                        draft.body_base64,
                        false,
                    ))
                });
                (id, label, payload)
            })
            .collect();
        self.busy = true;
        self.error.clear();
        cx.notify();
        let bridge = crate::bridge(cx);
        let task = cx.background_executor().spawn(async move {
            jobs.into_iter()
                .map(|(source, label, payload)| {
                    let result = payload.and_then(|p| bridge.replay(p).map_err(|e| e.to_string()));
                    ReplayResult {
                        source,
                        label,
                        result,
                    }
                })
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let results = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                for r in results {
                    this.results.retain(|old| old.source != r.source);
                    this.results.push(r);
                }
                cx.notify();
            });
        })
        .detach();
    }

    // --- share ----------------------------------------------------------------

    fn load_share(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.share_record = match self.share_id.as_deref().map(|id| Self::detail(id, cx)) {
            Some(Ok(record)) => serde_json::to_value(record).ok(),
            Some(Err(e)) => {
                self.error = e;
                None
            }
            None => None,
        };
        self.sync_share_preview(window, cx);
        cx.notify();
    }

    fn sync_share_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pretty = self
            .share_record
            .as_ref()
            .map(|r| redact_capture(r, &self.share_checked))
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or_default();
        self.share_preview_editor.update(cx, |ed, cx| {
            ed.set_highlighter("json", cx);
            ed.set_folding(true, window, cx);
            ed.set_value(pretty, window, cx);
        });
    }

    fn add_share_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = ui::value_of(&self.new_field, cx).trim().to_lowercase();
        if name.is_empty() {
            return;
        }
        if !self.share_fields.contains(&name) {
            self.share_fields.push(name.clone());
        }
        if !self.share_checked.contains(&name) {
            self.share_checked.push(name);
        }
        self.sync_share_preview(window, cx);
        cx.notify();
    }

    // --- scenarios ------------------------------------------------------------

    fn open_scenario(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.open_scenario = None;
        self.sc_number_error = None;
        if let Some(rule) = id
            .as_ref()
            .and_then(|id| self.scenarios.iter().find(|r| &r.id == id))
            .cloned()
        {
            self.hydrating = true;
            ui::set_input(&self.sc_name, rule.name.clone(), window, cx);
            ui::set_input(&self.sc_pattern, rule.pattern.clone(), window, cx);
            ui::set_input(&self.sc_method, rule.method.clone(), window, cx);
            ui::set_input(
                &self.sc_number,
                scenario_number(&rule)
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
                window,
                cx,
            );
            let action = rule.action.clone();
            self.sc_behavior_state.update(cx, |s, cx| {
                s.set_selected_value(&action, window, cx);
            });
            self.hydrating = false;
        }
        self.open_scenario = id;
        cx.notify();
    }

    fn sync_scenario_inputs(&mut self, cx: &mut Context<Self>) {
        if self.hydrating {
            return;
        }
        let Some(id) = self.open_scenario.clone() else {
            return;
        };
        let (name, pattern, method, number) = (
            ui::value_of(&self.sc_name, cx),
            ui::value_of(&self.sc_pattern, cx),
            ui::value_of(&self.sc_method, cx),
            ui::value_of(&self.sc_number, cx),
        );
        if let Some(rule) = self.scenarios.iter_mut().find(|r| r.id == id) {
            rule.name = name;
            rule.pattern = pattern;
            rule.method = components::method_value_from_label(&method);
            match validate_scenario_number(&rule.action, &number) {
                Ok(Some(n)) => {
                    self.sc_number_error = None;
                    match rule.action.as_str() {
                        "disconnect-after" => rule.event_count = n,
                        "delay-events" => rule.delay_ms = n as u32,
                        "http-error-once" => rule.status_code = n as u16,
                        _ => {}
                    }
                }
                Ok(None) => self.sc_number_error = None,
                Err(msg) => self.sc_number_error = Some(msg),
            }
            self.notice.clear();
        }
        cx.notify();
    }

    fn save_scenarios(&mut self, cx: &mut Context<Self>) {
        if self.sc_number_error.is_some() {
            return;
        }
        let rules = self.scenarios.clone();
        self.busy = true;
        self.error.clear();
        ui::spawn_bridge(
            cx,
            move |b| b.save_scenarios(rules.clone()).map(|_| rules),
            |this: &mut Self, result, _| {
                this.busy = false;
                match result {
                    Ok(rules) => {
                        this.scenarios_baseline = rules;
                        this.notice = "Scenarios saved.".into();
                    }
                    Err(e) => this.error = e,
                }
            },
        );
    }

    // --- workspaces -------------------------------------------------------------

    fn workspace_op(
        &mut self,
        notice: &'static str,
        op: impl FnOnce(
            &dyn crate::bridge::UiBackendBridge,
        ) -> crate::bridge::BridgeResult<WorkspaceList>
        + Send
        + 'static,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.error.clear();
        self.notice.clear();
        cx.notify();
        ui::spawn_bridge(cx, op, move |this: &mut Self, result, cx| {
            this.busy = false;
            match result {
                Ok(list) => {
                    this.workspaces = list;
                    this.renaming = None;
                    this.notice = notice.into();
                    if notice.starts_with("Workspace loaded") {
                        this.scenarios = (*crate::store(cx).read(cx).snapshot.scenarios).clone();
                        this.scenarios_baseline = this.scenarios.clone();
                        this.sc_number_error = None;
                    }
                }
                Err(e) => this.error = e,
            }
        });
    }

    // --- codecs -------------------------------------------------------------------

    fn edit_codec(
        &mut self,
        codec: Option<CodecProfile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hydrating = true;
        if let Some(c) = &codec {
            self.codec_baseline = self.codecs.iter().find(|x| x.id == c.id).cloned();
            ui::set_input(&self.c_name, c.name.clone(), window, cx);
            ui::set_input(&self.c_pattern, c.pattern.clone(), window, cx);
            ui::set_input(
                &self.c_bundle,
                c.bundle_id.clone().unwrap_or_default(),
                window,
                cx,
            );
            let kind = c.kind.clone();
            self.c_kind_state.update(cx, |s, cx| {
                s.set_selected_value(&kind, window, cx);
            });
            let (decode, encode) = (
                c.decode_source.clone().unwrap_or_default(),
                c.encode_source.clone().unwrap_or_default(),
            );
            self.c_decode
                .update(cx, |s, cx| s.set_value(decode, window, cx));
            self.c_encode
                .update(cx, |s, cx| s.set_value(encode, window, cx));
        } else {
            self.codec_baseline = None;
        }
        ui::set_input(&self.c_key, "", window, cx);
        self.codec_key_dirty = false;
        self.codec = codec;
        self.hydrating = false;
        self.notice.clear();
        cx.notify();
    }

    fn sync_codec_inputs(&mut self, cx: &mut Context<Self>) {
        if self.hydrating {
            return;
        }
        let Some(mut codec) = self.codec.clone() else {
            return;
        };
        codec.name = ui::value_of(&self.c_name, cx).trim().to_string();
        codec.pattern = ui::value_of(&self.c_pattern, cx).trim().to_string();
        let bundle = ui::value_of(&self.c_bundle, cx).trim().to_string();
        codec.bundle_id = (!bundle.is_empty()).then_some(bundle);
        if codec.kind == "custom-js" {
            let text = |e: &Entity<EditorState>| {
                Some(e.read(cx).value().to_string()).filter(|s| !s.trim().is_empty())
            };
            codec.decode_source = text(&self.c_decode);
            codec.encode_source = text(&self.c_encode);
        } else {
            codec.decode_source = None;
            codec.encode_source = None;
        }
        self.codec = Some(codec);
        self.notice.clear();
        cx.notify();
    }

    fn save_codecs(&mut self, codecs: Vec<CodecProfile>, cx: &mut Context<Self>) {
        self.save_codecs_with_key(codecs, None, cx);
    }

    fn save_codecs_with_key(
        &mut self,
        codecs: Vec<CodecProfile>,
        key: Option<(String, String)>,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.error.clear();
        cx.notify();
        ui::spawn_bridge(
            cx,
            move |b| {
                b.save_codecs(codecs.clone())?;
                if let Some((id, key)) = key {
                    b.set_codec_key(id, key)?;
                }
                Ok(codecs)
            },
            |this: &mut Self, result, _| {
                this.busy = false;
                match result {
                    Ok(list) => {
                        this.codecs = list;
                        this.codec = None;
                        this.codec_baseline = None;
                        this.codec_key_dirty = false;
                        this.notice = "Codecs saved.".into();
                    }
                    Err(e) => this.error = e,
                }
            },
        );
    }

    fn collect_codec(&self, cx: &App) -> Option<CodecProfile> {
        let mut codec = self.codec.clone()?;
        codec.name = ui::value_of(&self.c_name, cx).trim().to_string();
        codec.pattern = ui::value_of(&self.c_pattern, cx).trim().to_string();
        let bundle = ui::value_of(&self.c_bundle, cx).trim().to_string();
        codec.bundle_id = (!bundle.is_empty()).then_some(bundle);
        if codec.kind == "custom-js" {
            let text = |e: &Entity<EditorState>| {
                Some(e.read(cx).value().to_string()).filter(|s| !s.trim().is_empty())
            };
            codec.decode_source = text(&self.c_decode);
            codec.encode_source = text(&self.c_encode);
        } else {
            codec.decode_source = None;
            codec.encode_source = None;
        }
        Some(codec)
    }

    // --- rendering ------------------------------------------------------------------

    fn sync_capture_dropdown(&mut self, pick: Pick, window: &mut Window, cx: &mut Context<Self>) {
        let (selected_id, errors_only, state, sig_slot) = match pick {
            Pick::Mock => (
                self.mock_id.clone(),
                self.mock_errors_only,
                self.mock_capture_state.clone(),
                &self.mock_capture_sig,
            ),
            Pick::Share => (
                self.share_id.clone(),
                self.share_errors_only,
                self.share_capture_state.clone(),
                &self.share_capture_sig,
            ),
            Pick::Replay => return,
        };
        let (sig_rows, options): (Vec<(String, Option<u16>)>, Vec<SelectOption>) = {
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
                    capture_option_label(&r.method, r.status_code, &r.url),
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
                        capture_option_label(&r.method, r.status_code, &r.url),
                        r.id.clone(),
                    ),
                );
            }
            (sig_rows, options)
        };
        let next_sig = (sig_rows, selected_id.clone(), errors_only);
        if sig_slot.as_ref() == Some(&next_sig) {
            return;
        }
        match pick {
            Pick::Mock => self.mock_capture_sig = Some(next_sig),
            Pick::Share => self.share_capture_sig = Some(next_sig),
            Pick::Replay => {}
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

    fn render_capture_dropdown(
        &mut self,
        label: &str,
        pick: Pick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_capture_dropdown(pick, window, cx);
        let p = ui::palette(cx);
        let (state, errors_only, current_id, id_prefix) = match pick {
            Pick::Mock => (
                &self.mock_capture_state,
                self.mock_errors_only,
                self.mock_id.as_deref(),
                "mock-cap",
            ),
            Pick::Share => (
                &self.share_capture_state,
                self.share_errors_only,
                self.share_id.as_deref(),
                "share-cap",
            ),
            Pick::Replay => return div().into_any_element(),
        };
        let focused = crate::store(cx).read(cx).selection.focused_id.clone();
        let already_chosen = focused.as_deref().is_some() && focused.as_deref() == current_id;
        let use_disabled = focused.is_none() || already_chosen;
        let use_selected = focused.clone();
        ui::field(
            label.to_string(),
            div()
                .flex()
                .items_center()
                .gap(px(space::SM))
                .child(
                    div().flex_1().min_w(px(0.0)).child(
                        components::select_field(
                            SharedString::from(format!("{id_prefix}-select")),
                            state,
                            "Choose a capture",
                            None,
                            &p,
                        )
                        .with_size(Size::Medium)
                        .search_placeholder("Search captures")
                        .accessibility_label(label.to_string()),
                    ),
                )
                .child(
                    Button::new(SharedString::from(format!("{id_prefix}-errors")))
                        .label("Errors")
                        .small()
                        .selected(errors_only)
                        .tooltip("Only failed captures and 4xx/5xx responses")
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match pick {
                                Pick::Mock => this.mock_errors_only = !this.mock_errors_only,
                                Pick::Share => this.share_errors_only = !this.share_errors_only,
                                Pick::Replay => {}
                            }
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("{id_prefix}-use")))
                        .label("Use selected")
                        .small()
                        .tooltip(if already_chosen {
                            "Already selected"
                        } else if focused.is_some() {
                            "Use the request selected in the main window"
                        } else {
                            "Select a request in the main window first"
                        })
                        .disabled(use_disabled)
                        .when(!use_disabled, |b| b.cursor_pointer())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if let Some(id) = use_selected.clone() {
                                this.apply_pick(pick, id, window, cx);
                            }
                        })),
                ),
            &p,
        )
        .into_any_element()
    }

    fn render_picker(&self, label: &str, pick: Pick, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let query = ui::value_of(&self.query, cx);
        let chosen: Vec<String> = match pick {
            Pick::Replay => self.replay_ids.clone(),
            Pick::Mock => self.mock_id.iter().cloned().collect(),
            Pick::Share => self.share_id.iter().cloned().collect(),
        };
        let at_limit = pick == Pick::Replay && chosen.len() >= MAX_REPLAY;
        let errors_only = self.pick_errors;
        let filtering = errors_only || !query.trim().is_empty();
        let (focused, rows): (Option<String>, Vec<(String, String, String, Option<u16>)>) = {
            let store = crate::store(cx).read(cx);
            let rows = store
                .snapshot
                .records
                .iter()
                .filter(|r| r.kind != "tunnel")
                .filter(|r| {
                    !errors_only || r.error.is_some() || r.status_code.is_some_and(|s| s >= 400)
                })
                .filter(|r| ui::matches_list_search(&query, &[&r.url, &r.method, &r.id]))
                .take(200)
                .map(|r| (r.id.clone(), r.method.clone(), r.url.clone(), r.status_code))
                .collect();
            (store.selection.focused_id.clone(), rows)
        };
        let capped = rows.len() >= 200;
        let mut list = div()
            .id(SharedString::from(format!("pick-{pick:?}")))
            .max_h(px(176.0))
            // `overflow_hidden` sets both axes, so it must precede the scroll-axis override.
            .overflow_hidden()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.picker_scroll)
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
                    .child(ui::icon(IconName::Search, metrics::ICON_LG, p.muted))
                    .child(ui::muted(
                        if filtering {
                            "No matching captures"
                        } else {
                            "No captures yet — capture some traffic first"
                        },
                        &p,
                    ))
                    .when(filtering, |d| {
                        d.child(
                            Button::new(SharedString::from(format!("pick-reset-{pick:?}")))
                                .small()
                                .label("Reset filter")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    ui::set_input(&this.query, "", window, cx);
                                    this.pick_errors = false;
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        for (index, (id, method, url, status)) in rows.into_iter().enumerate() {
            let order = chosen.iter().position(|c| *c == id);
            let selected = order.is_some();
            let row_disabled = at_limit && !selected;
            let row_id = id.clone();
            let tip = if row_disabled {
                "20 of 20 selected — remove one to add another".to_string()
            } else {
                format!("{method} {url}")
            };
            let row = components::focusable_button(
                div()
                    .id(SharedString::from(format!("pick-{pick:?}-{id}")))
                    .aria_label(format!("{method} {url}"))
                    .flex()
                    .gap(px(space::MD))
                    .px(px(space::MD))
                    .h(px(metrics::ROW_HEIGHT_DENSE))
                    .flex_none()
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
                    .when(row_disabled, |d| {
                        d.opacity(components::disabled_opacity()).cursor_default()
                    })
                    .when(!row_disabled, |d| d.cursor_pointer())
                    .when(selected, |d| {
                        d.text_color(p.selection_text.to_hsla())
                            .hover(|s| s.bg(p.selection_hover.to_hsla()))
                    })
                    .when(!selected && !row_disabled, |d| {
                        d.hover(|s| s.bg(p.row_hover.to_hsla()))
                    })
                    .when(!row_disabled, |d| {
                        d.on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_pick(pick, row_id.clone(), window, cx)
                        }))
                    })
                    .when(pick == Pick::Replay, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .w(px(18.0))
                                .text_color(if selected {
                                    p.selection_muted.to_hsla()
                                } else {
                                    p.muted.to_hsla()
                                })
                                .child(SharedString::from(
                                    order.map(|o| (o + 1).to_string()).unwrap_or_default(),
                                )),
                        )
                    })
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
                    .child(
                        div()
                            .flex_none()
                            .w(px(36.0))
                            .flex()
                            .justify_end()
                            .text_color(
                                if selected {
                                    p.selection_text
                                } else {
                                    p.status_color(status)
                                }
                                .to_hsla(),
                            )
                            .child(SharedString::from(
                                status.map(|s| s.to_string()).unwrap_or_else(|| "—".into()),
                            )),
                    ),
                &p,
            );
            list = list.child(row);
        }
        let already_chosen = focused.as_ref().is_some_and(|id| chosen.contains(id));
        let use_disabled = focused.is_none() || already_chosen || at_limit;
        let use_selected = focused.clone();
        let controls = div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(text_field(&self.query, &p)),
            )
            .child(
                Button::new(SharedString::from(format!("pick-errors-{pick:?}")))
                    .label("Errors")
                    .small()
                    .selected(errors_only)
                    .tooltip("Only failed captures and 4xx/5xx responses")
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pick_errors = !this.pick_errors;
                        cx.notify();
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("pick-use-{pick:?}")))
                    .label("Use selected")
                    .small()
                    .tooltip(if already_chosen {
                        "Already selected"
                    } else if at_limit {
                        "20 of 20 selected"
                    } else if focused.is_some() {
                        "Use the request selected in the main window"
                    } else {
                        "Select a request in the main window first"
                    })
                    .disabled(use_disabled)
                    .when(!use_disabled, |b| b.cursor_pointer())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(id) = use_selected.clone() else {
                            return;
                        };
                        if pick == Pick::Replay && this.replay_ids.contains(&id) {
                            return;
                        }
                        this.apply_pick(pick, id, window, cx);
                    })),
            );
        ui::field(
            label.to_string(),
            div()
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .child(controls)
                .child(ui::nested_scroll_box(self.picker_scroll.clone(), list))
                .when(at_limit, |d| {
                    d.child(ui::muted(
                        "20 of 20 selected — remove one to add another.",
                        &p,
                    ))
                })
                .when(capped && !at_limit, |d| {
                    d.child(ui::muted(
                        "Showing the first 200 matches — refine the search to narrow it down.",
                        &p,
                    ))
                }),
            &p,
        )
        .into_any_element()
    }

    fn render_results(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        if self.results.is_empty() {
            return div().into_any_element();
        }
        let mut col = div().flex().flex_col().gap(px(space::MD)).child(
            div()
                .flex()
                .items_center()
                .gap(px(space::MD))
                .pt(px(space::XS))
                .child(ui::strong("Results"))
                .child(ui::muted(format!("{} sent", self.results.len()), &p))
                .child(div().flex_1())
                .child(
                    Button::new("replay-clear-results")
                        .label("Clear")
                        .small()
                        .ghost()
                        .tooltip("Dismiss these results")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.results.clear();
                            cx.notify();
                        })),
                ),
        );
        for (i, r) in self.results.iter().enumerate() {
            let label = SharedString::from(r.label.clone());
            let title = |tag: AnyElement| {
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
                            .child(label.clone()),
                    )
                    .child(tag)
            };
            let (card, key) = match &r.result {
                Ok(new_id) => {
                    let row = crate::store(cx)
                        .read(cx)
                        .snapshot
                        .records
                        .iter()
                        .find(|row| row.id == *new_id)
                        .cloned();
                    let status = row.as_ref().and_then(|r| r.status_code);
                    let summary = match &row {
                        Some(row) => format!(
                            "{} · {}",
                            status
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| row.state.clone()),
                            row.duration_ms
                                .map(crate::state::format_duration)
                                .unwrap_or_default()
                        ),
                        None => "Sent".into(),
                    };
                    let (open_id, cmp_left, cmp_right) =
                        (new_id.clone(), r.source.clone(), new_id.clone());
                    let card = ui::card(&p)
                        .child(title(
                            ui::pill(summary, p.status_color(status), &p).into_any_element(),
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(px(space::SM))
                                .child(
                                    Button::new(SharedString::from(format!("replay-open-{i}")))
                                        .label("Open")
                                        .small()
                                        .tooltip("Open the new capture in the inspector")
                                        .cursor_pointer()
                                        .on_click(move |_, _, cx| {
                                            Self::select_in_main(open_id.clone(), cx)
                                        }),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("replay-cmp-{i}")))
                                        .icon(IconName::GitCompare)
                                        .label("Compare with original")
                                        .small()
                                        .tooltip("Diff the replayed response against the original")
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(TestingEvent::Compare {
                                                left: cmp_left.clone(),
                                                right: cmp_right.clone(),
                                            })
                                        })),
                                ),
                        );
                    (card, new_id.clone())
                }
                Err(e) => {
                    let card = ui::card(&p)
                        .child(title(ui::pill("Failed", p.danger, &p).into_any_element()))
                        .child(ui::inline_error(e.clone(), &p));
                    (card, format!("err-{}", r.source))
                }
            };
            col = col.child(fade_slide_down(
                card,
                SharedString::from(format!("replay-result-{i}-{key}")),
                motion::MENU_SLIDE_PX,
                motion::CONTENT_SWAP_MS,
            ));
        }
        col.into_any_element()
    }

    fn render_replay(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let mut col = div().flex().flex_col().gap(px(space::LG)).min_w(px(0.0));
        col = col.child(self.render_picker(
            &format!(
                "Captures to replay ({}/{MAX_REPLAY})",
                self.replay_ids.len()
            ),
            Pick::Replay,
            cx,
        ));
        match (self.replay_ids.len(), self.active_replay_draft()) {
            (0, _) => {
                col = col.child(tool_empty_card(
                    IconName::Send,
                    "Choose a capture to replay",
                    "Pick a request above, tweak its method, URL, headers or body, and send it again. Select several captures to replay them as an ordered batch.",
                    None,
                    &p,
                ))
            }
            (1, Some(entry)) => {
                let draft = &entry.baseline;
                let body_text = self.r_body.read(cx).value().to_string();
                let body_replaced = if self.base64_mode {
                    body_text.trim() != draft.body_base64
                } else {
                    draft.text.as_deref() != Some(body_text.as_str())
                };
                let blocked = draft.encrypted || (draft.body_unavailable && !body_replaced);
                let send_disabled =
                    self.busy || blocked || ui::value_of(&self.r_url, cx).trim().is_empty();
                col = col
                    .when(draft.encrypted, |d| d.child(tone_banner(IconName::TriangleAlert, p.q_warn, "Encrypted tunnels cannot be replayed. Add the host to the TLS allowlist and capture it again.", &p)))
                    .when(draft.body_unavailable, |d| d.child(tone_banner(IconName::TriangleAlert, p.q_warn, "The original body was not retained. Replace it before sending.", &p)))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(space::LG))
                            .child(
                                div().w(px(132.0)).flex_none().child(ui::field(
                                    "Method",
                                    components::method_input(&self.r_method, &self.r_method_list, &p).with_size(Size::Medium),
                                    &p,
                                )),
                            )
                            .child(
                                div().flex_1().min_w(px(0.0)).child(ui::field(
                                    "Destination URL",
                                    text_field(&self.r_url, &p),
                                    &p,
                                )),
                            ),
                    )
                    // Collapsed by default, and the editor is clipped to its own box so it cannot
                    // run over `Body format`.
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(space::SM))
                            .child(components::disclosure_header(
                                "replay-headers",
                                format!(
                                    "Request headers ({})",
                                    header_line_count(&self.r_headers.read(cx).value())
                                ),
                                self.headers_open,
                                &p,
                                cx.listener(|this, _, _, cx| {
                                    this.headers_open = !this.headers_open;
                                    cx.notify();
                                }),
                            ))
                            .when(self.headers_open, |d| {
                                d.child(
                                    div().h(px(120.0)).flex_none().overflow_hidden().child(
                                        editor_support::wrap_editor(
                                            &self.r_headers,
                                            Editor::new(&self.r_headers)
                                                .h(px(120.0))
                                                .aria_label("Request headers"),
                                            self.parent_scroll.clone(),
                                        ),
                                    ),
                                )
                            }),
                    )
                    .child(ui::field(
                        "Body format",
                        div()
                            .flex()
                            .gap(px(space::XS))
                            .child(Button::new("body-text").label("Text / JSON").small().selected(!self.base64_mode).cursor_pointer().on_click(cx.listener(|this, _, window, cx| this.toggle_body_mode(false, window, cx))))
                            .child(Button::new("body-b64").label("Base64 / binary").small().selected(self.base64_mode).cursor_pointer().on_click(cx.listener(|this, _, window, cx| this.toggle_body_mode(true, window, cx)))),
                        &p,
                    ))
                    .child(ui::field(
                        "Request body",
                        div().h(px(180.0)).flex_none().overflow_hidden().child(
                            editor_support::wrap_editor(
                                &self.r_body,
                                Editor::new(&self.r_body)
                                    .h(px(180.0))
                                    .aria_label("Request body"),
                                self.parent_scroll.clone(),
                            ),
                        ),
                        &p,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .flex_none()
                            .items_center()
                            .gap(px(space::MD))
                            .child(
                                Button::new("replay-send")
                                    .primary()
                                    .icon(IconName::Send)
                                    .px(px(space::LG))
                                    .label(if self.busy { "Sending" } else { "Send request" })
                                    .disabled(send_disabled)
                                    .when(!send_disabled, |b| b.cursor_pointer())
                                    .on_click(cx.listener(|this, _, _, cx| this.send_single(cx))),
                            )
                            .child(ui::muted(
                                "Sends a new request; the original capture is left unchanged.",
                                &p,
                            )),
                    );
            }
            (n, _) if n > 1 => {
                let ids = self.replay_ids.clone();
                col = col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            Button::new("replay-all")
                                .primary()
                                .icon(IconName::Send)
                                .px(px(space::LG))
                                .label(SharedString::from(if self.busy {
                                    "Sending".to_string()
                                } else {
                                    format!("Replay all ({n})")
                                }))
                                .disabled(self.busy)
                                .when(!self.busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.results.clear();
                                    this.send_ids(ids.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new("replay-clear-selection")
                                .label("Clear selection")
                                .ghost()
                                .disabled(self.busy)
                                .when(!self.busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.replay_ids.clear();
                                    this.replay_drafts.clear();
                                    this.active_replay_id = None;
                                    this.hydrate_replay_editor(window, cx);
                                    cx.notify();
                                })),
                        )
                        .child(ui::muted(
                            "Requests are sent unchanged, in the order shown.",
                            &p,
                        )),
                );
                let mut list = div()
                    .flex()
                    .flex_col()
                    .rounded(px(radii::CARD))
                    .border_1()
                    .border_color(p.line.to_hsla())
                    .overflow_hidden();
                for (i, id) in self.replay_ids.clone().into_iter().enumerate() {
                    let label = Self::record_label(&id, cx);
                    let (send_id, remove_id) = (id.clone(), id);
                    list = list.child(
                        div()
                            .id(SharedString::from(format!("replay-row-{i}")))
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .px(px(space::MD))
                            .py(px(space::XS))
                            .bg(if i % 2 == 1 {
                                p.row_b.to_hsla()
                            } else {
                                p.row_a.to_hsla()
                            })
                            .hover(|s| s.bg(p.row_hover.to_hsla()))
                            .tooltip_text(label.clone())
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(20.0))
                                    .text_size(px(typography::TOOLBAR_LABEL))
                                    .text_color(p.muted.to_hsla())
                                    .child(SharedString::from(format!("{}.", i + 1))),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_size(px(typography::TOOLBAR_LABEL))
                                    .child(SharedString::from(label)),
                            )
                            .child(
                                Button::new(SharedString::from(format!("replay-one-{i}")))
                                    .label("Send")
                                    .small()
                                    .tooltip("Send only this request")
                                    .disabled(self.busy)
                                    .when(!self.busy, |b| b.cursor_pointer())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send_ids(vec![send_id.clone()], cx)
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("replay-drop-{i}")))
                                    .icon(IconName::X)
                                    .small()
                                    .ghost()
                                    .tooltip("Remove from the batch")
                                    .disabled(self.busy)
                                    .when(!self.busy, |b| b.cursor_pointer())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.apply_pick(
                                            Pick::Replay,
                                            remove_id.clone(),
                                            window,
                                            cx,
                                        )
                                    })),
                            ),
                    );
                }
                col = col.child(list);
            }
            _ => {}
        }
        if !self.results.is_empty() {
            col = col.child(self.render_results(cx));
        }
        col.into_any_element()
    }

    /// `Response preview`: status, header count, duration and the formatted body of the capture
    /// that will become the mock.
    fn render_mock_preview(&self, p: &crate::theme::StreamglassPalette, _cx: &App) -> AnyElement {
        let Some(preview) = self
            .mock_preview
            .as_ref()
            .filter(|_| self.mock_id.is_some())
        else {
            return tool_empty_card(
                IconName::PackagePlus,
                "Pick a capture to preview its response",
                "The mock answers matching requests with this capture's status, headers and body.",
                None,
                p,
            )
            .into_any_element();
        };
        ui::card(p)
            .child(
                div()
                    .text_size(px(typography::H3))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(p.muted.to_hsla())
                    .child("Response preview"),
            )
            .child(ui::muted(mock_preview_summary(preview), p))
            .child(
                div().h(px(220.0)).flex_none().overflow_hidden().child(
                    editor_support::wrap_editor(
                        &self.mock_preview_editor,
                        Editor::new(&self.mock_preview_editor)
                            .readonly(true)
                            .h(px(220.0))
                            .aria_label("Mock response preview"),
                        self.parent_scroll.clone(),
                    ),
                ),
            )
            .into_any_element()
    }

    fn render_mock(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let save_disabled = self.busy || self.mock_id.is_none();
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
            .child(self.render_capture_dropdown("Capture to mock", Pick::Mock, window, cx))
            .child(self.render_mock_preview(&p, cx))
            .child(ui::field("Mock name", text_field(&self.mock_name, &p), &p))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(space::MD))
                    .child(
                        Button::new("mock-save")
                            .primary()
                            .icon(IconName::PackagePlus)
                            .px(px(space::LG))
                            .label("Save capture as mock")
                            .tooltip(if self.mock_id.is_some() {
                                "Creates a disabled Map Local rule"
                            } else {
                                "Pick a capture first"
                            })
                            .disabled(save_disabled)
                            .when(!save_disabled, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(id) = this.mock_id.clone() else {
                                    return;
                                };
                                let name = ui::value_of(&this.mock_name, cx);
                                let revision =
                                    crate::store(cx).read(cx).snapshot.traffic_tools_revision;
                                this.busy = true;
                                this.error.clear();
                                ui::spawn_bridge(
                                    cx,
                                    move |b| {
                                        let payload = b.export_record(id, ExportKind::Fixture)?;
                                        let fixture: MapLocalRule = serde_json::from_slice(
                                            &payload.bytes,
                                        )
                                        .map_err(|e| {
                                            crate::bridge::BridgeError::Internal(e.to_string())
                                        })?;
                                        let mut config = b.get_traffic_tools()?;
                                        config.map_local_rules.push(mock_rule(fixture, &name));
                                        b.save_traffic_tools(config, revision)
                                    },
                                    |this: &mut Self, result, _| {
                                        this.busy = false;
                                        match result {
                                            Ok(_) => {
                                                this.mock_saved = true;
                                                this.notice =
                                                    "Saved as a disabled Map Local rule.".into();
                                            }
                                            Err(e) => this.error = e,
                                        }
                                    },
                                );
                            })),
                    )
                    .when(self.mock_saved, |d| {
                        d.child(
                            Button::new("mock-open")
                                .label("Open in Map Local")
                                .tooltip("Review and enable the new rule")
                                .cursor_pointer()
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(TestingEvent::OpenTool(ToolId::MapLocal))
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_share(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        // `Redact` box: a bordered group with a three-column checkbox grid.
        let mut fields = div().flex().flex_wrap().gap_y(px(space::XS));
        for (i, name) in self.share_fields.clone().into_iter().enumerate() {
            let checked = self.share_checked.contains(&name);
            fields = fields.child(
                div().w(gpui_kit::relative(0.33)).min_w(px(140.0)).child(
                    Checkbox::new(SharedString::from(format!("redact-{i}")))
                        .label(SharedString::from(name.clone()))
                        .checked(checked)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, on: &bool, window, cx| {
                            this.share_checked.retain(|f| *f != name);
                            if *on {
                                this.share_checked.push(name.clone());
                            }
                            this.sync_share_preview(window, cx);
                            cx.notify();
                        })),
                ),
            );
        }
        let redacted = self
            .share_record
            .as_ref()
            .map(|r| redact_capture(r, &self.share_checked));
        let pretty = redacted
            .as_ref()
            .and_then(|v| serde_json::to_string_pretty(v).ok());
        let redact_box = ui::card(&p)
            .gap(px(space::MD))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .child(
                        div()
                            .text_size(px(typography::H3))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.muted.to_hsla())
                            .child("Redact"),
                    )
                    .child(div().flex_1())
                    .child(ui::muted(
                        format!(
                            "{} of {} fields",
                            self.share_checked.len(),
                            self.share_fields.len()
                        ),
                        &p,
                    )),
            )
            .child(fields)
            .child(ui::divider(&p))
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(px(space::SM))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .max_w(px(260.0))
                            .child(ui::field(
                                "Add a field name",
                                text_field(&self.new_field, &p),
                                &p,
                            )),
                    )
                    .child(
                        Button::new("redact-add")
                            .icon(IconName::Plus)
                            .label("Add")
                            .tooltip("Also redact this header, query or JSON field name")
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_share_field(window, cx)),
                            ),
                    ),
            );
        let has_preview = pretty.is_some();
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
            .child(tone_banner(
                IconName::TriangleAlert,
                p.q_warn,
                "Redaction is by field name; check the preview for other secrets before sharing.",
                &p,
            ))
            .child(self.render_capture_dropdown("Capture to share", Pick::Share, window, cx))
            .child(redact_box)
            .when(!has_preview, |d| {
                d.child(tool_empty_card(
                    IconName::Share2,
                    "Pick a capture to preview the redacted export",
                    "Nothing leaves this Mac until you export; the preview shows exactly what would be written.",
                    None,
                    &p,
                ))
            })
            .when_some(pretty, |d, text| {
                let warnings: Vec<String> = redacted
                    .as_ref()
                    .and_then(|v| v.get("redactionWarnings"))
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|w| w.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let bytes = text.into_bytes();
                let name = format!(
                    "streamglass-redacted-{}.json",
                    self.share_id.clone().unwrap_or_default()
                );
                d.children(
                    warnings
                        .into_iter()
                        .map(|w| tone_banner(IconName::TriangleAlert, p.q_warn, w, &p)),
                )
                .child(
                    div().h(px(300.0)).flex_none().overflow_hidden().child(
                        editor_support::wrap_editor(
                            &self.share_preview_editor,
                            Editor::new(&self.share_preview_editor)
                                .readonly(true)
                                .h(px(300.0))
                                .aria_label("Redacted capture preview"),
                            self.parent_scroll.clone(),
                        ),
                    ),
                )
                .child(
                    div().flex().items_center().gap(px(space::MD)).child(
                        Button::new("share-export")
                            .primary()
                            .icon(IconName::Download)
                            .px(px(space::LG))
                            .label("Export redacted capture")
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                super::daily_tools::save_payload(name.clone(), bytes.clone(), cx)
                            }),
                    ),
                )
            })
            .into_any_element()
    }

    fn render_scenarios(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let mut gallery = div().flex().flex_wrap().gap(px(space::MD));
        for (key, title, hint) in SCENARIO_TEMPLATES {
            // `.scenario-gallery`: `repeat(auto-fill, minmax(210px, 1fr))`.
            gallery = gallery.child(
                ui::card(&p)
                    .id(SharedString::from(format!("scenario-card-{key}")))
                    .flex_1()
                    .min_w(px(210.0))
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    )
                    .child(ui::muted(hint, &p))
                    .child(
                        div().flex().pt(px(space::XS)).child(
                            Button::new(SharedString::from(format!("scenario-add-{key}")))
                                .icon(IconName::Plus)
                                .label("Add")
                                .small()
                                .tooltip(format!("Add “{title}” to this draft"))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let rule = fresh_scenario(key);
                                    let id = rule.id.clone();
                                    this.notice.clear();
                                    this.scenarios.push(rule);
                                    this.open_scenario(Some(id), window, cx);
                                })),
                        ),
                    ),
            );
        }
        let mut list = div().flex().flex_col().gap(px(space::MD));
        if self.scenarios.is_empty() {
            list = list.child(tool_empty_card(
                IconName::FlaskConical,
                "No scenarios yet",
                "Add a template above to simulate stream failures such as disconnects, slow events or a one-off HTTP error.",
                None,
                &p,
            ));
        }
        for rule in self.scenarios.clone() {
            let open = self.open_scenario.as_deref() == Some(rule.id.as_str());
            let persisted = self.scenarios_baseline.iter().any(|r| r.id == rule.id);
            let (toggle_id, enable_id, delete_id, delete_name) = (
                rule.id.clone(),
                rule.id.clone(),
                rule.id.clone(),
                rule.name.clone(),
            );
            let chevron = components::rotating_chevron(
                ("scenario-chev", SharedString::from(rule.id.clone())),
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
                            Switch::new(SharedString::from(format!(
                                "scenario-enabled-{}",
                                rule.id
                            )))
                            .small()
                            .checked(rule.enabled)
                            .accessibility_label(format!(
                                "{} {}",
                                if rule.enabled { "Disable" } else { "Enable" },
                                rule.name
                            ))
                            .tooltip(if rule.enabled {
                                "Disable scenario"
                            } else {
                                "Enable scenario"
                            })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                this.notice.clear();
                                this.scenarios
                                    .iter_mut()
                                    .filter(|r| r.id == enable_id)
                                    .for_each(|r| r.enabled = *on);
                                cx.notify();
                            })),
                        )
                        .child(components::focusable_button(
                            div()
                                .id(SharedString::from(format!("scenario-toggle-{}", rule.id)))
                                .aria_label(rule.name.clone())
                                .aria_expanded(open)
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
                                .child(div().flex_none().child(chevron))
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
                                                .text_color(if rule.enabled {
                                                    p.text.to_hsla()
                                                } else {
                                                    p.muted.to_hsla()
                                                })
                                                .child(rule.name.clone()),
                                        )
                                        .child(
                                            ui::muted(
                                                format!(
                                                    "{} · {} {}",
                                                    behavior_label(&rule.action),
                                                    components::method_label(&rule.method),
                                                    rule.pattern
                                                ),
                                                &p,
                                            )
                                            .min_w(px(0.0))
                                            .truncate(),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    let next = (!open).then(|| toggle_id.clone());
                                    this.open_scenario(next, window, cx);
                                })),
                            &p,
                        ))
                        .child(
                            Button::new(SharedString::from(format!("scenario-del-{}", rule.id)))
                                .label("Delete")
                                .small()
                                .ghost()
                                .tooltip("Remove from this draft (Save to apply, Revert to undo)")
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if !persisted {
                                        this.notice.clear();
                                        this.scenarios.retain(|r| r.id != delete_id);
                                        if this.open_scenario.as_deref() == Some(delete_id.as_str())
                                        {
                                            this.open_scenario = None;
                                            this.sc_number_error = None;
                                        }
                                        cx.notify();
                                        return;
                                    }
                                    let delete_id = delete_id.clone();
                                    let answer = confirm_delete(
                                        &format!("Delete scenario {delete_name}?"),
                                        Some("It is removed from this draft. Save to apply, or Revert to undo."),
                                        window,
                                        cx,
                                    );
                                    cx.spawn(async move |this, cx| {
                                        if answer.await {
                                            let _ = this.update(cx, |this, cx| {
                                                this.notice.clear();
                                                this.scenarios.retain(|r| r.id != delete_id);
                                                if this.open_scenario.as_deref()
                                                    == Some(delete_id.as_str())
                                                {
                                                    this.open_scenario = None;
                                                    this.sc_number_error = None;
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
                let number_label = match rule.action.as_str() {
                    "disconnect-after" => Some("Events"),
                    "delay-events" => Some("Delay (ms)"),
                    "http-error-once" => Some("HTTP status"),
                    _ => None,
                };
                let mut fields = vec![
                    ui::field("Name", text_field(&self.sc_name, &p), &p).into_any_element(),
                    ui::field("URL wildcard", text_field(&self.sc_pattern, &p), &p)
                        .into_any_element(),
                    ui::field(
                        "Method",
                        components::method_input(&self.sc_method, &self.sc_method_list, &p)
                            .with_size(Size::Medium),
                        &p,
                    )
                    .into_any_element(),
                ];
                if let Some(label) = number_label {
                    let invalid = self.sc_number_error;
                    let control = div()
                        .flex()
                        .flex_col()
                        .gap(px(space::XXS))
                        .child(
                            text_field(&self.sc_number, &p)
                                .when_some(invalid, |i, _| i.border_color(p.danger.to_hsla())),
                        )
                        .when_some(invalid, |d, msg| d.child(ui::error_text(msg, &p)));
                    fields.push(ui::field(label, control, &p).into_any_element());
                }
                let editor = div()
                    .flex()
                    .flex_col()
                    .gap(px(space::MD))
                    .pt(px(space::MD))
                    .child(ui::divider(&p))
                    .child(ui::field(
                        "Behavior",
                        components::select_field(
                            "scenario-behavior",
                            &self.sc_behavior_state,
                            "Choose behavior",
                            Some(260.0),
                            &p,
                        )
                        .with_size(Size::Medium)
                        .accessibility_label("Behavior"),
                        &p,
                    ))
                    .child(ui::grid(fields));
                card = card.child(fade_slide_down(
                    editor,
                    SharedString::from(format!("scenario-editor-{}", rule.id)),
                    motion::MENU_SLIDE_PX,
                    motion::CONTENT_SWAP_MS,
                ));
            }
            list = list.child(card);
        }
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
            .child(ui::field("Add from a template", gallery, &p))
            .child(list)
            .into_any_element()
    }

    fn render_workspaces(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let name_empty = ui::value_of(&self.workspace_name, cx).trim().is_empty();
        let mut list = div().flex().flex_col().gap(px(space::SM));
        if self.workspaces.workspaces.is_empty() {
            list = list.child(tool_empty_card(
                IconName::Layers,
                "No workspaces yet",
                "Save your rules, mocks, scenarios and network profile as a named workspace, then switch setups in one click. Captures are preserved when you switch.",
                None,
                &p,
            ));
        }
        for w in self.workspaces.workspaces.clone() {
            let active = self.workspaces.active_id.as_deref() == Some(w.id.as_str());
            let renaming = self.renaming.as_deref() == Some(w.id.as_str());
            let mut row = list_row(active, &p);
            row = if renaming {
                row.child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(text_field(&self.rename, &p).small()),
                )
            } else {
                row.child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .gap(px(space::MD))
                        .items_center()
                        .child(
                            div()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(SharedString::from(w.name.clone())),
                        )
                        .child(
                            ui::muted(format_workspace_time(&w.updated_at, Utc::now()), &p)
                                .id(SharedString::from(format!("ws-time-{}", w.id)))
                                .flex_none()
                                .tooltip_text(w.updated_at.clone()),
                        ),
                )
            };
            row = row.when(active, |d| d.child(ui::chip("Active", p.q_ok, &p)));
            let id = w.id.clone();
            row = if renaming {
                let id = id.clone();
                row.child(
                    Button::new(SharedString::from(format!("ws-rename-save-{id}")))
                        .small()
                        .label("Save")
                        .disabled(self.busy)
                        .when(!self.busy, |b| b.cursor_pointer())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let name = ui::value_of(&this.rename, cx).trim().to_string();
                            if name.is_empty() {
                                return;
                            }
                            let id = id.clone();
                            this.workspace_op(
                                "Workspace renamed.",
                                move |b| b.workspaces_rename(id, name),
                                cx,
                            );
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("ws-rename-cancel-{}", w.id)))
                        .small()
                        .label("Cancel")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.renaming = None;
                            cx.notify();
                        })),
                )
            } else {
                let (switch, update, rename, delete) = (
                    id.clone(),
                    (id.clone(), w.name.clone()),
                    (id.clone(), w.name.clone()),
                    (id.clone(), w.name.clone()),
                );
                let switch_disabled = self.busy || active;
                row.child(Button::new(SharedString::from(format!("ws-switch-{id}"))).small().label("Switch").disabled(switch_disabled).when(!switch_disabled, |b| b.cursor_pointer()).on_click(cx.listener(move |this, _, _, cx| {
                    let id = switch.clone();
                    this.workspace_op("Workspace loaded. Captures were preserved.", move |b| b.workspaces_load(id), cx);
                })))
                .child(div().w(px(1.0)).h(px(16.0)).flex_none().bg(p.line_subtle.to_hsla()))
                .child(Button::new(SharedString::from(format!("ws-update-{id}"))).small().label("Update").tooltip("Replace this saved workspace with the current configuration").disabled(self.busy).when(!self.busy, |b| b.cursor_pointer()).on_click(
                    cx.listener(move |_, _, window, cx| {
                        let (id, name) = update.clone();
                        let answer = components::confirm_in_window(
                            &format!("Update workspace {name}?"),
                            Some("This replaces the saved workspace with your current rules, mocks, scenarios, codecs and network profile."),
                            "Update",
                            true,
                            window,
                            cx,
                        );
                        cx.spawn(async move |this, cx| {
                            if answer.await {
                                let _ = this.update(cx, |this, cx| {
                                    this.workspace_op(
                                        "Current configuration saved.",
                                        move |b| b.workspaces_save(Some(id), name),
                                        cx,
                                    );
                                });
                            }
                        })
                        .detach();
                    }),
                ))
                .child(Button::new(SharedString::from(format!("ws-rename-{id}"))).small().label("Rename").disabled(self.busy).when(!self.busy, |b| b.cursor_pointer()).on_click(cx.listener(move |this, _, window, cx| {
                    this.renaming = Some(rename.0.clone());
                    ui::set_input(&this.rename, rename.1.clone(), window, cx);
                    cx.notify();
                })))
                .child(Button::new(SharedString::from(format!("ws-delete-{id}"))).small().ghost().label("Delete").disabled(self.busy).when(!self.busy, |b| b.cursor_pointer()).on_click(cx.listener(move |_, _, window, cx| {
                    let (id, name) = delete.clone();
                    let answer = confirm_delete(
                        &format!("Delete the workspace {name}?"),
                        Some("Its saved configuration is removed. Current rules and settings are not changed."),
                        window,
                        cx,
                    );
                    cx.spawn(async move |this, cx| {
                        if answer.await {
                            let _ = this.update(cx, |this, cx| this.workspace_op("Workspace deleted.", move |b| b.workspaces_delete(id), cx));
                        }
                    })
                    .detach();
                })))
            };
            list = list.child(row);
        }
        let ws_save_disabled = self.busy || name_empty;
        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
            .child(ui::field("Workspace name", text_field(&self.workspace_name, &p), &p))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(space::MD))
                    .child(Button::new("ws-save").primary().icon(IconName::Plus).px(px(space::LG)).label("Save current configuration").disabled(ws_save_disabled).when(!ws_save_disabled, |b| b.cursor_pointer()).on_click(cx.listener(
                        |this, _, window, cx| {
                            let name = ui::value_of(&this.workspace_name, cx).trim().to_string();
                            ui::set_input(&this.workspace_name, "", window, cx);
                            this.workspace_op("Current configuration saved.", move |b| b.workspaces_save(None, name), cx);
                        },
                    )))
                    .child(div().id("ws-scope").tooltip_text("Domains, rules, mocks, scenarios and network profiles. Switching saves the current one first.").child(ui::muted("No captures, credentials or keys", &p))),
            )
            .child(list)
            .into_any_element()
    }

    fn render_codecs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .min_w(px(0.0))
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
                            .child(ui::h2("Body codecs"))
                            .child(ui::muted(
                                "Decode encrypted or encoded bodies. Keys stay in memory for this session and are never exported.",
                                &p,
                            )),
                    )
                    .when(self.codec.is_none() && !self.codecs.is_empty(), |d| {
                        d.child(
                            Button::new("codec-add")
                                .icon(IconName::Plus)
                                .px(px(space::LG))
                                .label("Add codec")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.edit_codec(Some(new_codec()), window, cx)
                                })),
                        )
                    }),
            );
        let Some(codec) = self.codec.clone() else {
            if self.codecs.is_empty() {
                col = col.child(tool_empty_card(
                    IconName::Binary,
                    "No codecs yet",
                    "Add a codec to decode AES-encrypted, base64 or custom-encoded request and response bodies in the inspector.",
                    Some(
                        Button::new("codec-empty-add")
                            .primary()
                            .icon(IconName::Plus)
                            .px(px(space::LG))
                            .label("Add codec")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.edit_codec(Some(new_codec()), window, cx)
                            }))
                            .into_any_element(),
                    ),
                    &p,
                ));
            }
            for c in self.codecs.clone() {
                let (edit, delete) = (c.clone(), c.id.clone());
                let delete_name = c.name.clone();
                col = col.child(
                    list_row(false, &p)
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
                                        .text_color(if c.enabled {
                                            p.text.to_hsla()
                                        } else {
                                            p.muted.to_hsla()
                                        })
                                        .child(SharedString::from(c.name.clone())),
                                )
                                .child(
                                    ui::muted(
                                        format!(
                                            "{} · {}",
                                            c.kind,
                                            if c.pattern.is_empty() { "*" } else { c.pattern.as_str() }
                                        ),
                                        &p,
                                    )
                                    .min_w(px(0.0))
                                    .truncate(),
                                ),
                        )
                        .child(ui::pill(
                            if c.enabled { "Enabled" } else { "Disabled" },
                            if c.enabled { p.q_ok } else { p.muted },
                            &p,
                        ))
                        .child(
                            Button::new(SharedString::from(format!("codec-edit-{}", c.id)))
                                .small()
                                .label("Edit")
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_codec(Some(edit.clone()), window, cx)
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("codec-del-{}", c.id)))
                                .small()
                                .ghost()
                                .label("Delete")
                                .disabled(self.busy)
                                .when(!self.busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |_, _, window, cx| {
                                    let delete = delete.clone();
                                    let answer = confirm_delete(
                                        &format!("Delete the codec {delete_name}?"),
                                        Some("Bodies that matched it are shown undecoded again. Its session key is discarded."),
                                        window,
                                        cx,
                                    );
                                    cx.spawn(async move |this, cx| {
                                        if answer.await {
                                            let _ = this.update(cx, |this, cx| {
                                                let next: Vec<CodecProfile> = this
                                                    .codecs
                                                    .iter()
                                                    .filter(|c| c.id != delete)
                                                    .cloned()
                                                    .collect();
                                                this.save_codecs(next, cx);
                                            });
                                        }
                                    })
                                    .detach();
                                })),
                        ),
                );
            }
            return col.into_any_element();
        };
        let chips = |prefix: &'static str,
                     values: &'static [&'static str],
                     current: &str,
                     set: fn(&mut CodecProfile, &str),
                     cx: &mut Context<Self>| {
            let mut row = div().flex().flex_wrap().gap(px(space::XS));
            for value in values {
                row = row.child(
                    Button::new(SharedString::from(format!("{prefix}-{value}")))
                        .small()
                        .label(*value)
                        .selected(current == *value)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(c) = this.codec.as_mut() {
                                set(c, value);
                                this.notice.clear();
                            }
                            cx.notify();
                        })),
                );
            }
            row
        };
        let saved = self.codecs.iter().any(|c| c.id == codec.id);
        let editor = div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .child(ui::strong(if saved { "Edit codec" } else { "New codec" }))
                    .when(!saved, |d| d.child(ui::pill("Unsaved", p.q_warn, &p))),
            )
            .child(ui::grid(vec![
                ui::field("Name", text_field(&self.c_name, &p), &p).into_any_element(),
                ui::field("URL wildcard", text_field(&self.c_pattern, &p), &p).into_any_element(),
                ui::field("Bundle ID", text_field(&self.c_bundle, &p), &p).into_any_element(),
            ]))
            .child(ui::field(
                "Format",
                components::select_field(
                    "codec-kind",
                    &self.c_kind_state,
                    "Choose format",
                    Some(180.0), &p).with_size(Size::Medium)
                .accessibility_label("Format"),
                &p,
            ))
            .child(ui::field("Compression", chips("codec-comp", &CODEC_COMPRESSIONS, &codec.compression, |c, v| c.compression = v.into(), cx), &p))
            .child(ui::field("Key format", chips("codec-keyfmt", &CODEC_KEY_FORMATS, &codec.key_format, |c, v| c.key_format = v.into(), cx), &p))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::MD))
                    .child(
                        Switch::new("codec-enabled")
                            .small()
                            .label("Enabled")
                            .checked(codec.enabled)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                if let Some(c) = this.codec.as_mut() {
                                    c.enabled = *on;
                                    this.notice.clear();
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Switch::new("codec-allow-edit")
                            .small()
                            .label("Allow response re-encoding")
                            .checked(codec.allow_editing)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                if let Some(c) = this.codec.as_mut() {
                                    c.allow_editing = *on;
                                    this.notice.clear();
                                }
                                cx.notify();
                            })),
                    ),
            )
            .when(codec.kind == "custom-js", |d| {
                d.child(ui::muted("(body, headers, context) => text · sandboxed, no files or network · source is exported, keep secrets out", &p))
                    .child(ui::field("Decode function", div().h(px(130.0)).flex_none().overflow_hidden().child(editor_support::wrap_editor(&self.c_decode, Editor::new(&self.c_decode).h(px(130.0)).aria_label("Decode function"), self.parent_scroll.clone())), &p))
                    .child(ui::field("Encode function", div().h(px(130.0)).flex_none().overflow_hidden().child(editor_support::wrap_editor(&self.c_encode, Editor::new(&self.c_encode).h(px(130.0)).aria_label("Encode function"), self.parent_scroll.clone())), &p))
            })
            .when(codec.kind.starts_with("aes-"), |d| {
                d.child(ui::muted("AES profiles read base64(IV + ciphertext), optionally gzip. CBC/CTR cannot verify a key or plaintext.", &p))
            })
            .when(codec.kind.starts_with("aes-") && saved, |d| {
                let id = codec.id.clone();
                d.child(ui::field(
                    "Session key",
                    div().flex().gap(px(space::SM)).child(div().flex_1().min_w(px(0.0)).child(text_field(&self.c_key, &p))).child(Button::new("codec-key").icon(IconName::KeyRound).px(px(space::LG)).label("Set key").tooltip("Held in memory for this session only").disabled(self.busy).when(!self.busy, |b| b.cursor_pointer()).on_click(
                        cx.listener(move |this, _, window, cx| {
                            let key = ui::value_of(&this.c_key, cx);
                            this.hydrating = true;
                            ui::set_input(&this.c_key, "", window, cx);
                            this.codec_key_dirty = false;
                            this.hydrating = false;
                            let id = id.clone();
                            this.busy = true;
                            ui::spawn_bridge(cx, move |b| b.set_codec_key(id, key), |this: &mut Self, r, _| {
                                this.busy = false;
                                match r {
                                    Ok(()) => this.notice = "Session key updated.".into(),
                                    Err(e) => this.error = e,
                                }
                            });
                        }),
                    )),
                    &p,
                ))
            });
        col = col.child(fade_slide_down(
            editor,
            SharedString::from(format!("codec-editor-{}", codec.id)),
            motion::MENU_SLIDE_PX,
            motion::CONTENT_SWAP_MS,
        ));
        col.into_any_element()
    }

    /// Optional pinned footer controls for `ToolsWindow` (outside the scrolling body).
    pub fn render_footer(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = ui::palette(cx);
        match self.tool {
            ToolId::Scenarios => {
                let dirty = self.scenarios_dirty();
                let save_disabled = self.busy || !dirty || self.sc_number_error.is_some();
                Some(
                    div()
                        .flex()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            Button::new("scenarios-save")
                                .primary()
                                .px(px(space::LG))
                                .label(if self.busy { "Saving" } else { "Save" })
                                .tooltip(if self.sc_number_error.is_some() {
                                    "Fix invalid values before saving"
                                } else if !dirty {
                                    "No unsaved changes"
                                } else {
                                    "Save scenarios"
                                })
                                .disabled(save_disabled)
                                .when(!save_disabled, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _, _, cx| this.save_scenarios(cx))),
                        )
                        .when(dirty, |d| {
                            d.child(
                                Button::new("scenarios-revert")
                                    .px(px(space::LG))
                                    .label("Revert")
                                    .disabled(self.busy)
                                    .when(!self.busy, |b| b.cursor_pointer())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.scenarios = this.scenarios_baseline.clone();
                                        this.open_scenario = None;
                                        this.sc_number_error = None;
                                        this.notice.clear();
                                        cx.notify();
                                    })),
                            )
                            .child(ui::pill(
                                "Unsaved changes",
                                p.q_warn,
                                &p,
                            ))
                        })
                        .when(!dirty && !self.notice.is_empty(), |d| {
                            d.child(ui::muted(self.notice.clone(), &p))
                        })
                        .into_any_element(),
                )
            }
            ToolId::Codecs if self.codec.is_some() => {
                let dirty = self.codecs_dirty();
                Some(
                    div()
                        .flex()
                        .flex_1()
                        .min_w(px(0.0))
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            Button::new("codec-save")
                                .primary()
                                .px(px(space::LG))
                                .label(if self.busy { "Saving" } else { "Save" })
                                .disabled(self.busy)
                                .when(!self.busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(codec) = this.collect_codec(cx) {
                                        let next = upsert_codec(&this.codecs, codec);
                                        this.save_codecs(next, cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new("codec-cancel")
                                .px(px(space::LG))
                                .label("Cancel")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.edit_codec(None, window, cx)
                                })),
                        )
                        .when(dirty, |d| {
                            d.child(ui::pill("Unsaved changes", p.q_warn, &p))
                        })
                        .into_any_element(),
                )
            }
            _ => None,
        }
    }
}

fn scenario_number(rule: &ScenarioConfig) -> Option<u64> {
    match rule.action.as_str() {
        "disconnect-after" => Some(rule.event_count),
        "delay-events" => Some(rule.delay_ms as u64),
        "http-error-once" => Some(rule.status_code as u64),
        _ => None,
    }
}

impl Render for TestingToolsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let body = match self.tool {
            ToolId::Replay => self.render_replay(cx),
            ToolId::CreateMock => self.render_mock(window, cx),
            ToolId::Share => self.render_share(window, cx),
            ToolId::Scenarios => self.render_scenarios(window, cx),
            ToolId::Workspaces => self.render_workspaces(cx),
            _ => self.render_codecs(cx),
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
            .min_w(px(0.0))
            .when(!self.error.is_empty(), |d| {
                d.child(
                    tone_banner(IconName::CircleAlert, p.danger, self.error.clone(), &p).child(
                        Button::new("testing-err-dismiss")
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
            .when(
                !self.notice.is_empty()
                    && !(self.tool == ToolId::Scenarios && !self.scenarios_dirty()),
                |d| {
                    d.child(
                        tone_banner(IconName::CircleCheck, p.q_ok, self.notice.clone(), &p).child(
                            Button::new("testing-notice-dismiss")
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
                },
            )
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
    fn base64_round_trip_and_replay_text() {
        for text in ["", "a", "ab", "abc", "{\"x\":1}", "héllo ✓"] {
            assert_eq!(
                base64_decode(&ui::base64_encode(text.as_bytes())).unwrap(),
                text.as_bytes()
            );
            assert_eq!(
                decode_replay_text(&encode_replay_text(text).unwrap()).unwrap(),
                text
            );
        }
        assert!(base64_decode("a").is_err());
        assert!(base64_decode("!!!!").is_err());
        assert!(decode_replay_text(&ui::base64_encode(&[0xff, 0xfe])).is_err());
    }

    #[test]
    fn replay_headers_drop_encoding_only_when_text_changed() {
        let headers = vec![
            ("Content-Encoding".to_string(), "gzip".to_string()),
            ("content-length".to_string(), "10".to_string()),
            ("Accept".to_string(), "*/*".to_string()),
        ];
        assert_eq!(replay_headers(headers.clone(), false).len(), 3);
        assert_eq!(
            replay_headers(headers, true),
            vec![("Accept".to_string(), "*/*".to_string())]
        );
        let payload = replay_payload(
            " post ",
            " https://a.test/x ",
            "Accept: */*",
            "e30=".into(),
            true,
        );
        assert_eq!(payload["method"], "POST");
        assert_eq!(payload["url"], "https://a.test/x");
        assert_eq!(payload["headers"], json!([["Accept", "*/*"]]));
        assert_eq!(payload["bodyBase64"], "e30=");
    }

    #[test]
    fn redacts_headers_urls_and_json_bodies() {
        let record = json!({
            "url": "https://user:pw@api.test/v1?token=abc&page=2#frag",
            "bodyBase64": "c2VjcmV0",
            "request": {
                "headers": [["Authorization", "Bearer x"], ["Accept", "json"]],
                "body": "{\"password\":\"p\",\"data\":{\"cardNumber\":\"4111\",\"ok\":true}}"
            },
            "response": { "headers": {"Set-Cookie": "s=1"}, "body": "<html>" }
        });
        let out = redact_capture(&record, &["cardNumber".into()]);
        assert_eq!(
            out["url"],
            "https://[REDACTED]:[REDACTED]@api.test/v1?token=[REDACTED]&page=2"
        );
        assert!(
            out.get("bodyBase64").is_none(),
            "raw/base64 fields are dropped"
        );
        assert_eq!(
            out["request"]["headers"],
            json!([["Authorization", REDACTED], ["Accept", "json"]])
        );
        assert_eq!(out["response"]["headers"]["Set-Cookie"], REDACTED);
        let body: Value = serde_json::from_str(out["request"]["body"].as_str().unwrap()).unwrap();
        assert_eq!(
            body,
            json!({"password": REDACTED, "data": {"cardNumber": REDACTED, "ok": true}})
        );
        assert_eq!(out["response"]["body"], "[NON-JSON CONTENT OMITTED]");
        assert_eq!(out["redactionWarnings"].as_array().unwrap().len(), 1);
        assert_eq!(redact_url("not a url", &[]), None);
    }

    #[test]
    fn preview_formats_json_and_counts_lines() {
        assert_eq!(preview_body("{\"a\":1}"), "{\n  \"a\": 1\n}");
        assert_eq!(preview_body("plain"), "plain");
        assert!(preview_body(&"x".repeat(MOCK_PREVIEW_CHARS + 10)).ends_with('…'));
        assert_eq!(line_gutter(3), "1\n2\n3");
        assert_eq!(line_gutter(0), "1");
        assert_eq!(header_line_count("A: 1\n\n  \nB: 2"), 2);
        let summary = mock_preview_summary(&MockPreview {
            status: Some(200),
            headers: 7,
            duration_ms: None,
            body: String::new(),
        });
        assert_eq!(summary, "Status 200 · 7 headers");
        assert_eq!(
            mock_preview_summary(&MockPreview {
                status: None,
                headers: 1,
                duration_ms: None,
                body: String::new()
            }),
            "Status — · 1 header"
        );
    }

    #[test]
    fn scenarios_codecs_and_mocks() {
        let s = fresh_scenario("delay-events");
        assert!(!s.enabled);
        assert_eq!(
            (s.name.as_str(), s.pattern.as_str(), s.delay_ms),
            ("Delay data events", "*", 1000)
        );
        assert_eq!(
            behavior_label("http-error-once"),
            "HTTP error once, then normal"
        );
        assert_eq!(scenario_number(&s), Some(1000));
        let a = new_codec();
        let mut b = a.clone();
        b.name = "Renamed".into();
        let list = upsert_codec(&[a.clone()], b.clone());
        assert_eq!(list, vec![b]);
        assert_eq!(upsert_codec(&list, new_codec()).len(), 2);
        assert!(
            CODEC_KINDS.iter().all(|k| *k != "aes-gcm"),
            "engine formats only"
        );
        let fixture = MapLocalRule {
            id: "x".into(),
            name: "Fixture".into(),
            enabled: true,
            method: "GET".into(),
            pattern: "https://a.test/*".into(),
            status_code: 200,
            headers: vec![],
            body_base64: String::new(),
            file_name: None,
            event_delays_ms: None,
        };
        let rule = mock_rule(fixture, "  Orders ");
        assert!(!rule.enabled && rule.name == "Orders" && rule.id != "x");
    }

    #[test]
    fn replay_edit_state_tracks_dirtiness() {
        let baseline = ReplayDraft {
            method: "GET".into(),
            url: "https://api.test/v1".into(),
            headers: "Accept: application/json".into(),
            body_base64: "e30=".into(),
            text: Some("{}".into()),
            encrypted: false,
            body_unavailable: false,
        };
        let mut edit = ReplayEditState::from_draft(baseline.clone());
        assert!(!edit.is_dirty());
        edit.url = "https://api.test/v2".into();
        assert!(edit.is_dirty());
        edit.url = baseline.url.clone();
        assert!(!edit.is_dirty());
        edit.body = "{\"a\":1}".into();
        assert!(edit.body_changed());
        assert!(edit.is_dirty());

        let binary = ReplayDraft {
            text: None,
            ..baseline
        };
        let mut bin_edit = ReplayEditState::from_draft(binary);
        assert!(bin_edit.base64_mode);
        assert!(!bin_edit.is_dirty());
        bin_edit.body = "YWJj".into();
        assert!(bin_edit.is_dirty());
    }

    #[test]
    fn scenario_validation_and_workspace_time() {
        assert_eq!(
            validate_scenario_number("disconnect-after", "5"),
            Ok(Some(5))
        );
        assert!(validate_scenario_number("disconnect-after", "0").is_err());
        assert_eq!(validate_scenario_number("delay-events", "0"), Ok(Some(0)));
        assert!(validate_scenario_number("delay-events", "60001").is_err());
        assert_eq!(
            validate_scenario_number("http-error-once", "503"),
            Ok(Some(503))
        );
        assert!(validate_scenario_number("http-error-once", "200").is_err());
        assert_eq!(validate_scenario_number("context-only", "bad"), Ok(None));

        let now = DateTime::parse_from_rfc3339("2026-06-15T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            format_workspace_time("2026-06-15T11:59:30Z", now),
            "Updated just now"
        );
        assert_eq!(
            format_workspace_time("2026-06-15T11:45:00Z", now),
            "Updated 15 m ago"
        );
        assert_eq!(
            format_workspace_time("2026-06-15T09:00:00Z", now),
            "Updated 3 h ago"
        );
        assert!(format_workspace_time("2026-06-10T09:00:00Z", now).starts_with("Updated "));
        assert_eq!(format_workspace_time("not-a-date", now), "not-a-date");
        assert_eq!(
            capture_option_label("POST", Some(201), "https://api.test/items").as_ref(),
            "POST 201 https://api.test/items"
        );
        assert_eq!(
            capture_option_label("GET", None, "https://api.test/live").as_ref(),
            "GET — https://api.test/live"
        );
    }
}
