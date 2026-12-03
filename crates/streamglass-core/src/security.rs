//! Management boundary security, constant-time token verification, canonical Python JSON,
//! and HMAC-SHA256 approval stamps for MCP two-step `resolve_pending` (`backend/api.py`).

use std::fmt::Write as _;

use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::models::{CoreError, HmacApprovalStamp};

type HmacSha256 = Hmac<Sha256>;

/// Read `STREAMGLASS_ALLOW_DEV_ORIGIN=1` from the process environment.
pub fn allow_dev_origin_from_env() -> bool {
    std::env::var("STREAMGLASS_ALLOW_DEV_ORIGIN")
        .ok()
        .as_deref()
        == Some("1")
}

/// Read `STREAMGLASS_MCP_APPROVAL_KEY` bytes if configured.
pub fn mcp_approval_key_from_env() -> Option<Vec<u8>> {
    std::env::var("STREAMGLASS_MCP_APPROVAL_KEY")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|s| s.into_bytes())
}

/// Check exact `Host` header against `127.0.0.1:{port}` or `localhost:{port}` (`api.py:27-28`).
pub fn validate_host(host: Option<&str>, port: u16) -> Result<(), CoreError> {
    let expected_ip = format!("127.0.0.1:{port}");
    let expected_name = format!("localhost:{port}");
    match host {
        Some(h) if h == expected_ip || h == expected_name => Ok(()),
        _ => Err(CoreError::Forbidden {
            code: "host_denied".to_string(),
            message: "Invalid management host".to_string(),
        }),
    }
}

/// Check optional `Origin` header (`api.py:23-30`).
pub fn validate_origin(
    origin: Option<&str>,
    port: u16,
    allow_dev_origin: bool,
) -> Result<(), CoreError> {
    let Some(origin) = origin else {
        return Ok(());
    };
    let expected_ip = format!("http://127.0.0.1:{port}");
    let expected_name = format!("http://localhost:{port}");
    let allowed = origin == "app://streamglass"
        || origin == expected_ip
        || origin == expected_name
        || (allow_dev_origin
            && (origin == "http://127.0.0.1:5173" || origin == "http://localhost:5173"));
    if allowed {
        Ok(())
    } else {
        Err(CoreError::Forbidden {
            code: "origin_denied".to_string(),
            message: "Untrusted management origin".to_string(),
        })
    }
}

/// Compute CORS and `Cache-Control` response headers for an already-validated origin (`api.py:31-38`).
pub fn response_security_headers(origin: Option<&str>) -> Vec<(&'static str, String)> {
    let mut headers = vec![("Cache-Control", "no-store".to_string())];
    if let Some(origin) = origin {
        headers.push(("Access-Control-Allow-Origin", origin.to_string()));
        headers.push(("Vary", "Origin".to_string()));
        headers.push((
            "Access-Control-Allow-Headers",
            "Authorization, Content-Type".to_string(),
        ));
        headers.push((
            "Access-Control-Allow-Methods",
            "GET, PUT, POST, PATCH, DELETE, OPTIONS".to_string(),
        ));
    }
    headers
}

/// Constant-time Bearer token verification (`api.py:41-44`). Query `?token=` is never accepted.
pub fn verify_bearer_token(
    auth_header: Option<&str>,
    expected_token: &str,
) -> Result<(), CoreError> {
    let supplied = auth_header
        .and_then(|h| h.strip_prefix("Bearer "))
        .unwrap_or("");
    let ok = !expected_token.is_empty()
        && bool::from(supplied.as_bytes().ct_eq(expected_token.as_bytes()));
    if ok {
        Ok(())
    } else {
        Err(CoreError::Unauthorized(
            "Management token required".to_string(),
        ))
    }
}

/// Perform full request boundary check (Host, Origin, and Bearer token unless OPTIONS preflight).
pub fn check_management_boundary(
    method: &str,
    host: Option<&str>,
    origin: Option<&str>,
    auth_header: Option<&str>,
    port: u16,
    expected_token: &str,
    allow_dev_origin: bool,
) -> Result<(), CoreError> {
    validate_host(host, port)?;
    validate_origin(origin, port, allow_dev_origin)?;
    if method.eq_ignore_ascii_case("OPTIONS") {
        return Ok(());
    }
    verify_bearer_token(auth_header, expected_token)
}

/// Reproduce Python `json.dumps(val, sort_keys=True, separators=(",", ":"), ensure_ascii=True)` byte-for-byte.
pub fn canonical_python_json(value: &Value) -> Result<String, CoreError> {
    let mut out = String::new();
    write_canonical_value(value, &mut out)?;
    Ok(out)
}

fn write_canonical_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if (c as u32) <= 0x7e => out.push(c),
            c if (c as u32) <= 0xffff => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    let _ = write!(out, "\\u{:04x}", unit);
                }
            }
        }
    }
    out.push('"');
}

/// Format a finite `f64` identically to Python `repr(float)` / `json.dumps(float)`.
pub(crate) fn format_python_float(f: f64) -> String {
    if f == 0.0 {
        return if f.is_sign_negative() {
            "-0.0".to_string()
        } else {
            "0.0".to_string()
        };
    }
    let neg = f.is_sign_negative();
    let abs_sci = format!("{:e}", f.abs());
    let (mantissa, exp_str) = abs_sci
        .split_once('e')
        .expect("LowerExp format always includes 'e'");
    let exp: i32 = exp_str.parse().expect("valid exponent from LowerExp");
    let digits: String = mantissa
        .bytes()
        .filter(|&b| b != b'.')
        .map(|b| b as char)
        .collect();

    let mut out = String::new();
    if neg {
        out.push('-');
    }
    if !(-4..16).contains(&exp) {
        let mut chars = digits.chars();
        if let Some(first) = chars.next() {
            out.push(first);
        }
        let rest = chars.as_str();
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        out.push('e');
        out.push(if exp >= 0 { '+' } else { '-' });
        let _ = write!(out, "{:02}", exp.unsigned_abs());
    } else {
        let decpt = exp + 1;
        if decpt <= 0 {
            out.push_str("0.");
            for _ in 0..(-decpt) {
                out.push('0');
            }
            out.push_str(&digits);
        } else {
            let decpt_usize = decpt as usize;
            if decpt_usize >= digits.len() {
                out.push_str(&digits);
                for _ in 0..(decpt_usize - digits.len()) {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                out.push_str(&digits[..decpt_usize]);
                out.push('.');
                out.push_str(&digits[decpt_usize..]);
            }
        }
    }
    out
}

fn write_canonical_value(value: &Value, out: &mut String) -> Result<(), CoreError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                let _ = write!(out, "{i}");
            } else if let Some(u) = n.as_u64() {
                let _ = write!(out, "{u}");
            } else if let Some(f) = n.as_f64() {
                if !f.is_finite() {
                    return Err(CoreError::Validation(
                        "Nonfinite JSON number in canonical JSON".to_string(),
                    ));
                }
                out.push_str(&format_python_float(f));
            }
        }
        Value::String(s) => write_canonical_str(s, out),
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_value(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            out.push('{');
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical_str(k, out);
                out.push(':');
                write_canonical_value(v, out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

/// Compute lowercase hex SHA-256 stamp over `[gate_token, detail, value]` (`api.py:437-438`).
pub fn compute_gate_stamp(
    gate_token: &str,
    detail: &Value,
    value: &Value,
) -> Result<String, CoreError> {
    let canonical = canonical_python_json(&Value::Array(vec![
        Value::String(gate_token.to_string()),
        detail.clone(),
        value.clone(),
    ]))?;
    let digest = Sha256::digest(canonical.as_bytes());
    Ok(hex_lower(&digest))
}

/// Sign an approval stamp hex string using HMAC-SHA256 (`api.py:475`).
pub fn sign_approval_stamp(key: &[u8], stamp_hex: &str) -> Result<String, CoreError> {
    if key.is_empty() {
        return Err(CoreError::Forbidden {
            code: "approval_required".to_string(),
            message: "MCP approval key is not configured".to_string(),
        });
    }
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|e| CoreError::Internal(format!("Invalid HMAC key: {e}")))?;
    mac.update(stamp_hex.as_bytes());
    Ok(hex_lower(&mac.finalize().into_bytes()))
}

/// Verify an MCP approval proof against `stamp_hex` in constant time (`api.py:474-477`).
/// When `key` is empty, all edits requiring approval are refused.
pub fn verify_approval_stamp(key: &[u8], stamp_hex: &str, supplied_hex: Option<&str>) -> bool {
    if key.is_empty() {
        return false;
    }
    let Some(supplied) = supplied_hex else {
        return false;
    };
    if supplied.len() != 64 {
        return false;
    }
    let Ok(expected) = sign_approval_stamp(key, stamp_hex) else {
        return false;
    };
    bool::from(supplied.as_bytes().ct_eq(expected.as_bytes()))
}

/// Build body summary for breakpoint approval previews (`api.py:392-398`).
pub fn body_summary(body: Option<&[u8]>) -> Value {
    let Some(body) = body else {
        return serde_json::json!({ "available": false });
    };
    let head = &body[..body.len().min(4096)];
    let sample_cow = String::from_utf8_lossy(head);
    let sample: String = sample_cow.chars().take(1000).collect();
    let text_preview = if sample.contains('\0') || sample.contains('\u{FFFD}') {
        Value::Null
    } else {
        Value::String(sample.clone())
    };
    let preview_truncated = body.len() > sample.len();
    let sha = hex_lower(&Sha256::digest(body));
    serde_json::json!({
        "bytes": body.len(),
        "sha256": sha,
        "textPreview": text_preview,
        "previewTruncated": preview_truncated,
    })
}

/// Build response diff summary for breakpoint approval previews (`api.py:400-411`).
pub fn response_changes(
    original_status: u16,
    original_headers: &[(String, String)],
    original_raw: Option<&[u8]>,
    edited_status: u16,
    edited_headers: &[(String, String)],
    edited_raw: Option<&[u8]>,
) -> Value {
    let mut names_order: Vec<String> = Vec::new();
    for (name, _) in original_headers.iter().chain(edited_headers.iter()) {
        let lower = name.to_ascii_lowercase();
        if !names_order.contains(&lower) {
            names_order.push(lower);
        }
    }

    let get_all = |headers: &[(String, String)], target: &str| -> Vec<String> {
        headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(target))
            .map(|(_, v)| v.clone())
            .collect()
    };

    let mut changed: Vec<String> = names_order
        .into_iter()
        .filter(|name| get_all(original_headers, name) != get_all(edited_headers, name))
        .collect();

    changed.sort_by_key(|name| !(name == "location" || name == "refresh"));
    let total_changed = changed.len();

    let headers_preview: Vec<Value> = changed
        .into_iter()
        .take(12)
        .map(|name| {
            let values = get_all(edited_headers, &name);
            let preview: Vec<String> = values
                .iter()
                .take(2)
                .map(|v| v.chars().take(512).collect())
                .collect();
            let truncated = name.chars().count() > 160
                || values.len() > preview.len()
                || values.iter().take(2).any(|v| v.chars().count() > 512);
            let name_cut: String = name.chars().take(160).collect();
            serde_json::json!({
                "name": name_cut,
                "values": preview,
                "truncated": truncated,
            })
        })
        .collect();

    let omitted_headers = total_changed.saturating_sub(headers_preview.len());
    let body_val = if original_raw == edited_raw {
        Value::String("unchanged".to_string())
    } else {
        body_summary(edited_raw)
    };

    serde_json::json!({
        "status": [original_status, edited_status],
        "headers": headers_preview,
        "omittedHeaders": omitted_headers,
        "body": body_val,
    })
}

/// Format `scheme://[host]:port` for redirect approval details (`api.py:426-429`).
pub fn format_server_name(scheme: &str, host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("{scheme}://[{host}]:{port}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

/// Build an [`HmacApprovalStamp`] for an event gate edit (`api.py:416-419`).
pub fn event_gate_approval(
    gate_token: &str,
    value: &Value,
    original_raw: &[u8],
    edited_raw: &[u8],
) -> Result<Option<HmacApprovalStamp>, CoreError> {
    if original_raw == edited_raw {
        return Ok(None);
    }
    let mut detail = Map::new();
    detail.insert("kind".to_string(), Value::String("event".to_string()));
    detail.insert("changes".to_string(), body_summary(Some(edited_raw)));
    let detail_val = Value::Object(detail.clone());
    let stamp = compute_gate_stamp(gate_token, &detail_val, value)?;
    detail.remove("kind");
    Ok(Some(HmacApprovalStamp {
        kind: "event".to_string(),
        stamp,
        detail,
    }))
}

/// Build an [`HmacApprovalStamp`] for a request redirect gate edit (`api.py:420-431`).
pub fn redirect_gate_approval(
    gate_token: &str,
    value: &Value,
    original: (&str, &str, u16),
    edited: (&str, &str, u16),
) -> Result<Option<HmacApprovalStamp>, CoreError> {
    if original == edited {
        return Ok(None);
    }
    let source_server = format_server_name(original.0, original.1, original.2);
    let server = format_server_name(edited.0, edited.1, edited.2);
    let mut detail = Map::new();
    detail.insert("kind".to_string(), Value::String("redirect".to_string()));
    detail.insert("sourceServer".to_string(), Value::String(source_server));
    detail.insert("server".to_string(), Value::String(server));
    let detail_val = Value::Object(detail.clone());
    let stamp = compute_gate_stamp(gate_token, &detail_val, value)?;
    detail.remove("kind");
    Ok(Some(HmacApprovalStamp {
        kind: "redirect".to_string(),
        stamp,
        detail,
    }))
}

/// Build an [`HmacApprovalStamp`] for a response gate edit (`api.py:432-436`).
#[allow(clippy::too_many_arguments)]
pub fn response_gate_approval(
    gate_token: &str,
    value: &Value,
    original_status: u16,
    original_headers: &[(String, String)],
    original_raw: Option<&[u8]>,
    edited_status: u16,
    edited_headers: &[(String, String)],
    edited_raw: Option<&[u8]>,
) -> Result<Option<HmacApprovalStamp>, CoreError> {
    if original_status == edited_status
        && original_headers == edited_headers
        && original_raw == edited_raw
    {
        return Ok(None);
    }
    let changes = response_changes(
        original_status,
        original_headers,
        original_raw,
        edited_status,
        edited_headers,
        edited_raw,
    );
    let mut detail = Map::new();
    detail.insert("kind".to_string(), Value::String("response".to_string()));
    detail.insert("changes".to_string(), changes);
    let detail_val = Value::Object(detail.clone());
    let stamp = compute_gate_stamp(gate_token, &detail_val, value)?;
    detail.remove("kind");
    Ok(Some(HmacApprovalStamp {
        kind: "response".to_string(),
        stamp,
        detail,
    }))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
