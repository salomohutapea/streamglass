//! Shared single-record export formatting (`backend/api.py:export` & MCP `export_capture`).
//!
//! By default (`include_metadata = false`), exports return only the body (or an array of SSE
//! event `data` payloads) with valid JSON texts parsed into structured JSON values and non-JSON
//! request/response bodies returned as `.txt` plain text. When `include_metadata = true`, exports
//! include the full request/response/event metadata with JSON `body`/`data` strings formatted as
//! JSON objects/values.

use std::borrow::Cow;
use std::path::Path;

use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

use crate::body_store::{hydrate_message_from_disk, load_spilled_events};
use crate::models::{CaptureRecord, CoreError};

/// Formatted single-record export payload shared across the HTTP API, desktop bridge, and MCP.
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedRecord {
    pub text: String,
    pub content_type: &'static str,
    pub filename: String,
    pub is_json: bool,
}

/// Parse `text` as strict JSON (empty string returns `None`; `NaN`/`Infinity` and excessive
/// nesting are rejected by `serde_json`).
#[must_use]
pub fn parse_json_text(text: &str) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(text).ok()
}

/// Parse `text` as JSON when valid, otherwise keep it as a JSON string value.
#[must_use]
pub fn parsed_or_raw(text: &str) -> Value {
    parse_json_text(text).unwrap_or_else(|| Value::String(text.to_string()))
}

/// Longest normalized endpoint kept in an export file name.
const MAX_ENDPOINT_CHARS: usize = 80;

/// Export file name `{ID}_{timestamp}_{normalizedEndpoint}_{kind}.{ext}`, for example
/// `12_20261204-153012_v1-chat_request.json`. The ID is the record's request number; the
/// timestamp is the capture start in local time.
#[must_use]
pub fn export_filename(item: &CaptureRecord, kind: &str, ext: &str) -> String {
    format!("{}_{kind}.{ext}", export_stem(item))
}

/// `{ID}_{timestamp}_{normalizedEndpoint}`, shared by export files, bundle folders and names.
#[must_use]
pub fn export_stem(item: &CaptureRecord) -> String {
    let id = item.seq.map_or_else(
        || {
            let short: String = item.id.chars().take(8).collect();
            normalize_file_part(&short, "record")
        },
        |seq| seq.to_string(),
    );
    let url = item
        .request
        .as_ref()
        .and_then(|req| req.url.as_deref())
        .unwrap_or(&item.url);
    format!(
        "{id}_{}_{}",
        export_timestamp(item.started_at),
        normalized_endpoint(url)
    )
}

fn export_timestamp(started_at: f64) -> String {
    use chrono::TimeZone as _;

    if !started_at.is_finite() {
        return "unknown".to_string();
    }
    let secs = started_at.floor() as i64;
    match chrono::Local.timestamp_opt(secs, 0) {
        chrono::LocalResult::Single(time) | chrono::LocalResult::Ambiguous(time, _) => {
            time.format("%Y%m%d-%H%M%S").to_string()
        }
        chrono::LocalResult::None => "unknown".to_string(),
    }
}

/// URL path without query or fragment, with each run of characters outside `[A-Za-z0-9._]`
/// replaced by `-` (`/v1/chat?x=1` becomes `v1-chat`). Falls back to the host for `/`.
#[must_use]
pub fn normalized_endpoint(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (authority, path) = match rest.find('/') {
        Some(at) => rest.split_at(at),
        None => (rest, ""),
    };
    let endpoint = normalize_file_part(path, "");
    if !endpoint.is_empty() {
        return endpoint;
    }
    let host = authority.rsplit('@').next().unwrap_or(authority);
    normalize_file_part(host, "root")
}

fn normalize_file_part(value: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(value.len().min(MAX_ENDPOINT_CHARS));
    for ch in value.chars() {
        if out.len() >= MAX_ENDPOINT_CHARS {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '.' || ch == '_' {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

/// POSIX single-quote one shell argument unconditionally (`'` becomes `'\''`). Every byte,
/// including newlines, `$`, backticks and `;`, is literal inside the quotes, so the result is
/// always exactly one argument. Shared by every "Copy as cURL" builder.
#[must_use]
pub fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Shell-quote `s` only when it contains a byte outside a conservative safe set. `@` is
/// always quoted so a curl value that curl could read as a file name stands out.
fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_string()
    } else {
        shell_single_quote(s)
    }
}

/// True when curl would read `-H` / `--data-binary` style values starting with `@` from a local
/// file. Header lines starting with `@` are dropped from exported commands.
fn curl_header_reads_file(name: &str) -> bool {
    name.trim_start().starts_with('@')
}

fn format_curl(item: &CaptureRecord) -> Result<ExportedRecord, CoreError> {
    use base64::Engine as _;

    let req = item
        .request
        .as_ref()
        .ok_or_else(|| CoreError::Validation("Request is unavailable".to_string()))?;
    let method = req.method.as_deref().unwrap_or(&item.method);
    let url = req.url.as_deref().unwrap_or(&item.url);
    let mut parts = vec!["curl".to_string(), "-X".to_string(), shlex_quote(method)];
    // A URL that starts with `-` would otherwise be parsed as a curl option.
    if url.starts_with('-') {
        parts.push("--url".to_string());
    }
    parts.push(shlex_quote(url));
    for (key, val) in &req.headers {
        let lower = key.to_ascii_lowercase();
        if lower != "content-length"
            && lower != "host"
            && lower != "transfer-encoding"
            && !curl_header_reads_file(key)
        {
            parts.push("-H".to_string());
            parts.push(shlex_quote(&format!("{key}: {val}")));
        }
    }
    let raw = if !req.body_base64.is_empty() {
        STANDARD
            .decode(&req.body_base64)
            .map_err(|_| CoreError::Validation("Invalid base64 body".to_string()))?
    } else {
        req.body.as_bytes().to_vec()
    };
    let mut prefix = String::new();
    if !raw.is_empty() {
        if raw.contains(&0) {
            let b64 = if !req.body_base64.is_empty() {
                req.body_base64.clone()
            } else {
                STANDARD.encode(&raw)
            };
            prefix = format!("printf %s {} | base64 --decode | ", shlex_quote(&b64));
            parts.push("--data-binary".to_string());
            parts.push("@-".to_string());
        } else if let Ok(utf8) = std::str::from_utf8(&raw) {
            // `--data-raw` sends the bytes as-is; `--data-binary` would treat a leading `@`
            // as "upload this local file" (for example `@.ssh/id_rsa`).
            parts.push("--data-raw".to_string());
            parts.push(shlex_quote(utf8));
        } else {
            let b64 = if !req.body_base64.is_empty() {
                req.body_base64.clone()
            } else {
                STANDARD.encode(&raw)
            };
            prefix = format!("printf %s {} | base64 --decode | ", shlex_quote(&b64));
            parts.push("--data-binary".to_string());
            parts.push("@-".to_string());
        }
    }
    Ok(ExportedRecord {
        text: format!("{prefix}{}", parts.join(" ")),
        content_type: "text/plain; charset=utf-8",
        filename: export_filename(item, "curl", "sh"),
        is_json: false,
    })
}

/// A ZIP archive of every export format for one or more captures ("Export all").
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedBundle {
    pub bytes: Vec<u8>,
    pub filename: String,
    /// Captures that contributed at least one file.
    pub record_count: usize,
}

/// Bundle the cURL, request, response and (when the capture has any) SSE event exports of
/// `items` into one ZIP. One capture puts its files at the archive root; several get a folder
/// each, named like the files (`{ID}_{timestamp}_{endpoint}`). A format that cannot be exported
/// (for example a body streamed without being retained) is listed in `NOT_EXPORTED.txt`
/// instead of failing the whole bundle. Encrypted tunnels are skipped.
pub fn export_record_bundle(
    items: &[CaptureRecord],
    include_metadata: bool,
) -> Result<ExportedBundle, CoreError> {
    export_record_bundle_formats(items, None, include_metadata)
}

/// Like [`export_record_bundle`], but with `only` set to one format (`curl`, `request`,
/// `response` or `events`) the ZIP holds just that format for every capture. Used to export a
/// multi-row selection in one file.
pub fn export_record_bundle_formats(
    items: &[CaptureRecord],
    only: Option<&str>,
    include_metadata: bool,
) -> Result<ExportedBundle, CoreError> {
    export_record_bundle_formats_with_bodies(items, only, include_metadata, None)
}

/// Like [`export_record_bundle_formats`], hydrating disk-spilled bodies and SSE events from
/// `bodies_dir` when present.
pub fn export_record_bundle_formats_with_bodies(
    items: &[CaptureRecord],
    only: Option<&str>,
    include_metadata: bool,
    bodies_dir: Option<&Path>,
) -> Result<ExportedBundle, CoreError> {
    if let Some(fmt) = only
        && !matches!(fmt, "curl" | "request" | "response" | "events")
    {
        return Err(CoreError::Validation(format!(
            "Unknown export format: {fmt}"
        )));
    }
    let exportable: Vec<&CaptureRecord> = items.iter().filter(|r| r.kind != "tunnel").collect();
    if exportable.is_empty() {
        return Err(CoreError::Validation(
            "SSL inspection is required to export HTTP contents from an encrypted tunnel"
                .to_string(),
        ));
    }
    let single = exportable.len() == 1;
    let mut zip = crate::zip::ZipWriter::new();
    let mut skipped = Vec::new();
    let mut record_count = 0usize;
    for item in &exportable {
        let folder = if single {
            String::new()
        } else {
            format!("{}/", export_stem(item))
        };
        let has_events = !item.events.is_empty() || item.event_count > 0;
        let formats: Vec<&str> = match only {
            Some("events") if !has_events => {
                skipped.push(format!("{folder}events: No SSE events"));
                Vec::new()
            }
            Some(fmt) => vec![fmt],
            None => {
                let mut all = vec!["curl", "request", "response"];
                if has_events {
                    all.push("events");
                }
                all
            }
        };
        let mut wrote = false;
        for fmt in formats {
            match export_record_data_with_bodies(item, fmt, include_metadata, bodies_dir) {
                Ok(exported) => {
                    zip.add_file(
                        &format!("{folder}{}", exported.filename),
                        exported.text.as_bytes(),
                    )?;
                    wrote = true;
                }
                Err(CoreError::Validation(reason)) => {
                    skipped.push(format!("{folder}{fmt}: {reason}"));
                }
                Err(err) => return Err(err),
            }
        }
        if wrote {
            record_count += 1;
        }
    }
    if !skipped.is_empty() {
        let mut note = String::from("These exports were not included:\n\n");
        for line in &skipped {
            note.push_str(line);
            note.push('\n');
        }
        zip.add_file("NOT_EXPORTED.txt", note.as_bytes())?;
    }
    let label = only.unwrap_or("all");
    let filename = if single {
        format!("{}_{label}.zip", export_stem(exportable[0]))
    } else {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64());
        let suffix = only.map(|f| format!("_{f}")).unwrap_or_default();
        format!(
            "streamglass_{}-captures{suffix}_{}.zip",
            exportable.len(),
            export_timestamp(now)
        )
    };
    Ok(ExportedBundle {
        bytes: zip.finish()?,
        filename,
        record_count,
    })
}

/// Format a capture record export (`curl`, `request`, `response`, or `events`).
pub fn export_record_data(
    item: &CaptureRecord,
    fmt: &str,
    include_metadata: bool,
) -> Result<ExportedRecord, CoreError> {
    export_record_data_with_bodies(item, fmt, include_metadata, None)
}

/// Format a capture record export (`curl`, `request`, `response`, or `events`), lazily hydrating
/// disk-spilled bodies or SSE events from `bodies_dir` when present.
pub fn export_record_data_with_bodies(
    item: &CaptureRecord,
    fmt: &str,
    include_metadata: bool,
    bodies_dir: Option<&Path>,
) -> Result<ExportedRecord, CoreError> {
    if item.kind == "tunnel" {
        return Err(CoreError::Validation(
            "SSL inspection is required to export HTTP contents from an encrypted tunnel"
                .to_string(),
        ));
    }

    let exported_stage = if fmt == "curl" { "request" } else { fmt };
    let hydrated: Cow<'_, CaptureRecord> = match exported_stage {
        "request"
            if item
                .request
                .as_ref()
                .is_some_and(crate::models::HttpMessage::has_stored_body) =>
        {
            let mut copy = item.clone();
            if let Some(req) = copy.request.as_mut() {
                hydrate_message_from_disk(bodies_dir, req, fmt == "curl" || include_metadata)?;
            }
            Cow::Owned(copy)
        }
        "response"
            if item
                .response
                .as_ref()
                .is_some_and(crate::models::HttpMessage::has_stored_body) =>
        {
            let mut copy = item.clone();
            if let Some(resp) = copy.response.as_mut() {
                hydrate_message_from_disk(bodies_dir, resp, include_metadata)?;
            }
            Cow::Owned(copy)
        }
        "events" if item.events_file.as_deref().is_some_and(|s| !s.is_empty()) => {
            let mut copy = item.clone();
            if let (Some(dir), Some(rel)) = (bodies_dir, copy.events_file.as_deref()) {
                let extra = load_spilled_events(dir, rel)?;
                copy.events.extend(extra);
            }
            Cow::Owned(copy)
        }
        _ => Cow::Borrowed(item),
    };
    let item = hydrated.as_ref();
    if exported_stage == "request"
        && item
            .request
            .as_ref()
            .and_then(|m| m.body_unavailable)
            .unwrap_or(false)
    {
        return Err(CoreError::Validation(
            "Full body export is unavailable because this message was streamed without retaining \
             its body."
                .to_string(),
        ));
    }
    if exported_stage == "response"
        && item
            .response
            .as_ref()
            .and_then(|m| m.body_unavailable)
            .unwrap_or(false)
    {
        return Err(CoreError::Validation(
            "Full body export is unavailable because this message was streamed without retaining \
             its body."
                .to_string(),
        ));
    }

    if fmt == "curl" {
        return format_curl(item);
    }

    if fmt == "events" {
        if include_metadata {
            let mut events = Vec::with_capacity(item.events.len());
            for event in &item.events {
                let wire = event.to_wire_event();
                let mut val = serde_json::to_value(&wire)?;
                if let Some(obj) = val.as_object_mut()
                    && let Some(data_str) =
                        obj.get("data").and_then(Value::as_str).map(str::to_string)
                {
                    obj.insert("data".to_string(), parsed_or_raw(&data_str));
                }
                events.push(val);
            }
            return Ok(ExportedRecord {
                text: serde_json::to_string_pretty(&events)?,
                content_type: "application/json; charset=utf-8",
                filename: export_filename(item, "event", "json"),
                is_json: true,
            });
        }
        let bodies: Vec<Value> = item
            .events
            .iter()
            .map(|event| parsed_or_raw(event.data.as_deref().unwrap_or("")))
            .collect();
        return Ok(ExportedRecord {
            text: serde_json::to_string_pretty(&bodies)?,
            content_type: "application/json; charset=utf-8",
            filename: export_filename(item, "event", "json"),
            is_json: true,
        });
    }

    if fmt != "request" && fmt != "response" {
        return Err(CoreError::Validation("Unknown export format".to_string()));
    }

    let stage = if fmt == "request" {
        item.request.as_ref()
    } else {
        item.response.as_ref()
    };

    if include_metadata {
        let mut val = serde_json::to_value(stage)?;
        if let Some(obj) = val.as_object_mut()
            && let Some(body_str) = obj.get("body").and_then(Value::as_str).map(str::to_string)
        {
            obj.insert("body".to_string(), parsed_or_raw(&body_str));
        }
        return Ok(ExportedRecord {
            text: serde_json::to_string_pretty(&val)?,
            content_type: "application/json; charset=utf-8",
            filename: export_filename(item, fmt, "json"),
            is_json: true,
        });
    }

    let body = stage.map(|m| m.body.as_str()).unwrap_or("");
    if let Some(parsed) = parse_json_text(body) {
        return Ok(ExportedRecord {
            text: serde_json::to_string_pretty(&parsed)?,
            content_type: "application/json; charset=utf-8",
            filename: export_filename(item, fmt, "json"),
            is_json: true,
        });
    }

    Ok(ExportedRecord {
        text: body.to_string(),
        content_type: "text/plain; charset=utf-8",
        filename: export_filename(item, fmt, "txt"),
        is_json: false,
    })
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use serde_json::json;

    use super::*;
    use crate::models::{HttpMessage, SseEvent};

    fn sample_record() -> CaptureRecord {
        CaptureRecord {
            id: "rec-1".into(),
            seq: Some(7),
            started_at: 1_700_000_000.0,
            kind: "request".into(),
            method: "POST".into(),
            url: "https://api.example.test/v1/chat".into(),
            state: "complete".into(),
            request: Some(HttpMessage {
                method: Some("POST".into()),
                url: Some("https://api.example.test/v1/chat".into()),
                headers: vec![
                    ("Host".into(), "api.example.test".into()),
                    ("X-Custom".into(), "1".into()),
                ],
                body: r#"{"prompt":"hi","count":2}"#.into(),
                body_base64: STANDARD.encode(r#"{"prompt":"hi","count":2}"#),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![("content-type".into(), "text/plain".into())],
                body: "plain response text".into(),
                ..Default::default()
            }),
            events: vec![
                SseEvent {
                    sequence: 1,
                    event: Some("delta".into()),
                    data: Some(r#"{"token":"hello"}"#.into()),
                    raw: Some("data: {\"token\":\"hello\"}\n\n".into()),
                    ..Default::default()
                },
                SseEvent {
                    sequence: 2,
                    event: Some("done".into()),
                    data: Some("[DONE]".into()),
                    raw: Some("data: [DONE]\n\n".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }
    }

    /// Expected name for `sample_record()`; the timestamp is local time, so compute it the same way.
    fn name(kind: &str, ext: &str) -> String {
        format!(
            "7_{}_v1-chat_{kind}.{ext}",
            export_timestamp(1_700_000_000.0)
        )
    }

    #[test]
    fn export_names_use_request_number_time_and_endpoint() {
        assert_eq!(
            normalized_endpoint("https://api.example.test/v1/chat?x=1#f"),
            "v1-chat"
        );
        assert_eq!(
            normalized_endpoint("https://api.example.test/"),
            "api.example.test"
        );
        assert_eq!(
            normalized_endpoint("http://user@host.test:8080"),
            "host.test-8080"
        );
        assert_eq!(
            normalized_endpoint("https://a.test/users/42/%20x"),
            "users-42-20x"
        );
        assert_eq!(normalized_endpoint(""), "root");
        assert!(normalized_endpoint(&format!("https://a.test/{}", "a".repeat(200))).len() <= 80);
        assert_eq!(export_timestamp(f64::NAN), "unknown");

        let mut rec = sample_record();
        rec.seq = None;
        assert!(export_filename(&rec, "curl", "sh").starts_with("rec-1_"));
    }

    #[test]
    fn bundle_can_hold_one_format() {
        let rec = sample_record();
        let mut other = sample_record();
        other.id = "rec-2".into();
        other.seq = Some(8);
        other.events.clear();
        other.event_count = 0;
        let bundle =
            export_record_bundle_formats(&[rec.clone(), other.clone()], Some("curl"), false)
                .unwrap();
        assert_eq!(bundle.record_count, 2);
        assert!(bundle.filename.contains("-captures_curl_"));
        let names = zip_names(&bundle.bytes);
        assert_eq!(names.iter().filter(|n| n.ends_with("_curl.sh")).count(), 2);
        assert!(!names.iter().any(|n| n.ends_with(".json")));

        // Events only: the capture without events is listed, not fatal.
        let bundle = export_record_bundle_formats(&[rec, other], Some("events"), false).unwrap();
        assert_eq!(bundle.record_count, 1);
        assert!(zip_names(&bundle.bytes).contains(&"NOT_EXPORTED.txt".to_string()));
        assert!(export_record_bundle_formats(&[sample_record()], Some("x"), false).is_err());
    }

    #[test]
    fn bundle_zips_every_format_and_lists_what_it_could_not_export() {
        let rec = sample_record();
        let bundle = export_record_bundle(std::slice::from_ref(&rec), false).unwrap();
        assert_eq!(bundle.record_count, 1);
        assert_eq!(
            bundle.filename,
            format!("7_{}_v1-chat_all.zip", export_timestamp(1_700_000_000.0))
        );
        let names = zip_names(&bundle.bytes);
        for (kind, ext) in [
            ("curl", "sh"),
            ("request", "json"),
            ("response", "txt"),
            ("event", "json"),
        ] {
            assert!(names.contains(&name(kind, ext)), "{names:?}");
        }

        // Two captures get a folder each; an unavailable body is listed, not fatal.
        let mut other = sample_record();
        other.id = "rec-2".into();
        other.seq = Some(8);
        other.events.clear();
        other.response.as_mut().unwrap().body_unavailable = Some(true);
        let mut tunnel = sample_record();
        tunnel.kind = "tunnel".into();
        let bundle = export_record_bundle(&[rec, other, tunnel], false).unwrap();
        assert_eq!(bundle.record_count, 2);
        let names = zip_names(&bundle.bytes);
        assert!(
            names
                .iter()
                .any(|n| n.starts_with("7_") && n.contains("/7_") && n.ends_with("_curl.sh"))
        );
        assert!(
            names
                .iter()
                .any(|n| n.starts_with("8_") && n.ends_with("_request.json"))
        );
        assert!(
            !names
                .iter()
                .any(|n| n.starts_with("8_") && n.contains("_response."))
        );
        assert!(
            !names
                .iter()
                .any(|n| n.starts_with("8_") && n.contains("_event."))
        );
        assert!(names.contains(&"NOT_EXPORTED.txt".to_string()));
    }

    fn zip_names(bytes: &[u8]) -> Vec<String> {
        // Walk local file headers (`PK\x03\x04`): name length at 26, extra at 28, data after.
        let mut names = Vec::new();
        let mut at = 0;
        while at + 30 <= bytes.len() && bytes[at..at + 4] == [0x50, 0x4b, 0x03, 0x04] {
            let size = u32::from_le_bytes(bytes[at + 18..at + 22].try_into().unwrap()) as usize;
            let name_len = u16::from_le_bytes([bytes[at + 26], bytes[at + 27]]) as usize;
            let extra = u16::from_le_bytes([bytes[at + 28], bytes[at + 29]]) as usize;
            names.push(String::from_utf8(bytes[at + 30..at + 30 + name_len].to_vec()).unwrap());
            at += 30 + name_len + extra + size;
        }
        names
    }

    #[test]
    fn body_only_json_and_plain_text_exports() {
        let rec = sample_record();

        let req = export_record_data(&rec, "request", false).unwrap();
        assert!(req.is_json);
        assert_eq!(req.filename, name("request", "json"));
        assert_eq!(req.content_type, "application/json; charset=utf-8");
        let req_val: Value = serde_json::from_str(&req.text).unwrap();
        assert_eq!(req_val, json!({ "prompt": "hi", "count": 2 }));

        let resp = export_record_data(&rec, "response", false).unwrap();
        assert!(!resp.is_json);
        assert_eq!(resp.filename, name("response", "txt"));
        assert_eq!(resp.content_type, "text/plain; charset=utf-8");
        assert_eq!(resp.text, "plain response text");

        let events = export_record_data(&rec, "events", false).unwrap();
        assert!(events.is_json);
        assert_eq!(events.filename, name("event", "json"));
        let ev_val: Value = serde_json::from_str(&events.text).unwrap();
        assert_eq!(ev_val, json!([{ "token": "hello" }, "[DONE]"]));
    }

    #[test]
    fn metadata_exports_keep_envelope_and_parse_json_bodies() {
        let rec = sample_record();

        let req = export_record_data(&rec, "request", true).unwrap();
        let req_val: Value = serde_json::from_str(&req.text).unwrap();
        assert_eq!(req_val["method"], "POST");
        assert_eq!(req_val["body"], json!({ "prompt": "hi", "count": 2 }));

        let resp = export_record_data(&rec, "response", true).unwrap();
        let resp_val: Value = serde_json::from_str(&resp.text).unwrap();
        assert_eq!(resp_val["statusCode"], 200);
        assert_eq!(resp_val["body"], "plain response text");

        let events = export_record_data(&rec, "events", true).unwrap();
        let ev_val: Value = serde_json::from_str(&events.text).unwrap();
        assert_eq!(ev_val[0]["data"], json!({ "token": "hello" }));
        assert_eq!(ev_val[1]["data"], "[DONE]");
        assert!(ev_val[0]["rawBase64"].is_string());
    }

    #[test]
    fn rejects_non_standard_json_constants_and_handles_missing_stage() {
        assert_eq!(parse_json_text(""), None);
        assert_eq!(parse_json_text("NaN"), None);
        assert_eq!(parse_json_text("Infinity"), None);
        assert_eq!(parsed_or_raw("NaN"), json!("NaN"));

        let mut no_resp = sample_record();
        no_resp.response = None;
        let body_only = export_record_data(&no_resp, "response", false).unwrap();
        assert_eq!(body_only.filename, name("response", "txt"));
        assert_eq!(body_only.text, "");
        let with_meta = export_record_data(&no_resp, "response", true).unwrap();
        assert_eq!(with_meta.filename, name("response", "json"));
        assert_eq!(with_meta.text, "null");
    }

    #[test]
    fn curl_and_error_contracts() {
        let mut rec = sample_record();
        let curl = export_record_data(&rec, "curl", false).unwrap();
        assert_eq!(curl.filename, name("curl", "sh"));
        assert!(!curl.text.contains("Host:"));
        assert!(curl.text.contains("-H 'X-Custom: 1'"));

        rec.request.as_mut().unwrap().body_base64 = STANDARD.encode(b"\x00\xffbin");
        let bin_curl = export_record_data(&rec, "curl", false).unwrap();
        assert!(bin_curl.text.starts_with("printf %s "));
        assert!(bin_curl.text.contains("| base64 --decode | "));

        assert!(export_record_data(&rec, "xml", false).is_err());
        rec.kind = "request".into();
        rec.request.as_mut().unwrap().body_base64.clear();
        rec.request.as_mut().unwrap().body = "@.ssh/id_rsa".into();
        let at_curl = export_record_data(&rec, "curl", false).unwrap();
        assert!(
            at_curl.text.ends_with("--data-raw '@.ssh/id_rsa'"),
            "{}",
            at_curl.text
        );
        assert!(!at_curl.text.contains("--data-binary"));
        rec.kind = "tunnel".into();
        assert!(export_record_data(&rec, "request", false).is_err());
    }

    /// Splits a generated command with a minimal POSIX parser (single quotes, double quotes and
    /// backslashes) so tests can prove each value stays one literal argument.
    fn posix_split(cmd: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_word = false;
        let mut chars = cmd.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '\'' => {
                    in_word = true;
                    for q in chars.by_ref() {
                        if q == '\'' {
                            break;
                        }
                        cur.push(q);
                    }
                }
                '\\' => {
                    in_word = true;
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                }
                c if c.is_whitespace() => {
                    if in_word {
                        out.push(std::mem::take(&mut cur));
                        in_word = false;
                    }
                }
                c => {
                    assert!(
                        !matches!(c, ';' | '|' | '&' | '$' | '`' | '"' | '(' | ')' | '<' | '>'),
                        "unquoted metacharacter {c:?} in {cmd}"
                    );
                    in_word = true;
                    cur.push(c);
                }
            }
        }
        if in_word {
            out.push(cur);
        }
        out
    }

    #[test]
    fn curl_quotes_hostile_values_as_single_arguments() {
        let mut rec = sample_record();
        let req = rec.request.as_mut().unwrap();
        req.method = Some("GET;rm -rf ~".into());
        req.url = Some("https://api.example.test/a b'$(id)".into());
        req.headers = vec![
            ("X-Quote".into(), "it's \"$HOME\"\nnext".into()),
            ("@/etc/hosts".into(), "x".into()),
        ];
        req.body_base64.clear();
        req.body = "line1\n'quoted' `id` $(whoami)".into();
        let text = export_record_data(&rec, "curl", false).unwrap().text;
        let argv = posix_split(&text);
        assert_eq!(
            argv,
            vec![
                "curl",
                "-X",
                "GET;rm -rf ~",
                "https://api.example.test/a b'$(id)",
                "-H",
                "X-Quote: it's \"$HOME\"\nnext",
                "--data-raw",
                "line1\n'quoted' `id` $(whoami)",
            ]
        );

        req_url_dash(&mut rec);
        let text = export_record_data(&rec, "curl", false).unwrap().text;
        assert!(text.contains(" --url -o/tmp/x"), "{text}");
    }

    fn req_url_dash(rec: &mut CaptureRecord) {
        rec.request.as_mut().unwrap().url = Some("-o/tmp/x".into());
    }

    #[test]
    fn shell_single_quote_always_quotes() {
        assert_eq!(shell_single_quote(""), "''");
        assert_eq!(shell_single_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_single_quote("GET;rm -rf ~"), "'GET;rm -rf ~'");
    }
}
