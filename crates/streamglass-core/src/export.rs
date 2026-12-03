//! Shared single-record export formatting (`backend/api.py:export` & MCP `export_capture`).
//!
//! By default (`include_metadata = false`), exports return only the body (or an array of SSE
//! event `data` payloads) with valid JSON texts parsed into structured JSON values and non-JSON
//! request/response bodies returned as `.txt` plain text. When `include_metadata = true`, exports
//! include the full request/response/event metadata with JSON `body`/`data` strings formatted as
//! JSON objects/values.

use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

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

fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

fn format_curl(item: &CaptureRecord) -> Result<ExportedRecord, CoreError> {
    use base64::Engine as _;

    let req = item
        .request
        .as_ref()
        .ok_or_else(|| CoreError::Validation("Request is unavailable".to_string()))?;
    let method = req.method.as_deref().unwrap_or(&item.method);
    let url = req.url.as_deref().unwrap_or(&item.url);
    let mut parts = vec![
        "curl".to_string(),
        "-X".to_string(),
        shlex_quote(method),
        shlex_quote(url),
    ];
    for (key, val) in &req.headers {
        let lower = key.to_ascii_lowercase();
        if lower != "content-length" && lower != "host" && lower != "transfer-encoding" {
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
            parts.push("--data-binary".to_string());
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
        filename: format!("{}.sh", item.id),
        is_json: false,
    })
}

/// Format a capture record export (`curl`, `request`, `response`, or `events`).
pub fn export_record_data(
    item: &CaptureRecord,
    fmt: &str,
    include_metadata: bool,
) -> Result<ExportedRecord, CoreError> {
    if item.kind == "tunnel" {
        return Err(CoreError::Validation(
            "SSL inspection is required to export HTTP contents from an encrypted tunnel"
                .to_string(),
        ));
    }

    let exported_stage = if fmt == "curl" { "request" } else { fmt };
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
                filename: format!("{}-events.json", item.id),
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
            filename: format!("{}-events.json", item.id),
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
            filename: format!("{}-{fmt}.json", item.id),
            is_json: true,
        });
    }

    let body = stage.map(|m| m.body.as_str()).unwrap_or("");
    if let Some(parsed) = parse_json_text(body) {
        return Ok(ExportedRecord {
            text: serde_json::to_string_pretty(&parsed)?,
            content_type: "application/json; charset=utf-8",
            filename: format!("{}-{fmt}.json", item.id),
            is_json: true,
        });
    }

    Ok(ExportedRecord {
        text: body.to_string(),
        content_type: "text/plain; charset=utf-8",
        filename: format!("{}-{fmt}.txt", item.id),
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

    #[test]
    fn body_only_json_and_plain_text_exports() {
        let rec = sample_record();

        let req = export_record_data(&rec, "request", false).unwrap();
        assert!(req.is_json);
        assert_eq!(req.filename, "rec-1-request.json");
        assert_eq!(req.content_type, "application/json; charset=utf-8");
        let req_val: Value = serde_json::from_str(&req.text).unwrap();
        assert_eq!(req_val, json!({ "prompt": "hi", "count": 2 }));

        let resp = export_record_data(&rec, "response", false).unwrap();
        assert!(!resp.is_json);
        assert_eq!(resp.filename, "rec-1-response.txt");
        assert_eq!(resp.content_type, "text/plain; charset=utf-8");
        assert_eq!(resp.text, "plain response text");

        let events = export_record_data(&rec, "events", false).unwrap();
        assert!(events.is_json);
        assert_eq!(events.filename, "rec-1-events.json");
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
        assert_eq!(body_only.filename, "rec-1-response.txt");
        assert_eq!(body_only.text, "");
        let with_meta = export_record_data(&no_resp, "response", true).unwrap();
        assert_eq!(with_meta.filename, "rec-1-response.json");
        assert_eq!(with_meta.text, "null");
    }

    #[test]
    fn curl_and_error_contracts() {
        let mut rec = sample_record();
        let curl = export_record_data(&rec, "curl", false).unwrap();
        assert_eq!(curl.filename, "rec-1.sh");
        assert!(!curl.text.contains("Host:"));
        assert!(curl.text.contains("-H 'X-Custom: 1'"));

        rec.request.as_mut().unwrap().body_base64 = STANDARD.encode(b"\x00\xffbin");
        let bin_curl = export_record_data(&rec, "curl", false).unwrap();
        assert!(bin_curl.text.starts_with("printf %s "));
        assert!(bin_curl.text.contains("| base64 --decode | "));

        assert!(export_record_data(&rec, "xml", false).is_err());
        rec.kind = "tunnel".into();
        assert!(export_record_data(&rec, "request", false).is_err());
    }
}
