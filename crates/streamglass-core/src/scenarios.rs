//! 1-to-1 port of `backend/lab.py` (scenarios, capture-derived Map Local fixtures, and replay validation).

use std::collections::HashSet;

use base64::Engine as _;

use crate::lan_guard::fnmatch_case;
use crate::models::{CaptureRecord, CoreError, MAX_BODY, MapLocalRule, ScenarioConfig, new_uuid};

/// Result of evaluating a scenario rule on an SSE event (`lab.py:53-66`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScenarioEventDecision {
    pub forward: bool,
    pub delay_ms: u32,
    pub disconnect_after: bool,
}

impl Default for ScenarioEventDecision {
    fn default() -> Self {
        Self {
            forward: true,
            delay_ms: 0,
            disconnect_after: false,
        }
    }
}

/// Synthetic one-time HTTP error produced by an `http-error-once` scenario (`lab.py:46-50`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScenarioHttpError {
    pub rule_id: String,
    pub status_code: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Find the first enabled scenario matching `method` and `url` (`lab.py:35-38`).
pub fn matching_scenario<'a>(
    scenarios: &'a [ScenarioConfig],
    bypass: bool,
    method: &str,
    url: &str,
) -> Option<&'a ScenarioConfig> {
    if bypass {
        return None;
    }
    scenarios.iter().find(|rule| {
        rule.enabled
            && (rule.method == "*" || rule.method.eq_ignore_ascii_case(method))
            && fnmatch_case(&rule.pattern, url)
    })
}

/// Apply request-phase scenario matching and `http-error-once` tracking (`lab.py:41-50`).
pub fn on_request(
    scenarios: &[ScenarioConfig],
    scenario_used: &mut HashSet<String>,
    bypass: bool,
    method: &str,
    url: &str,
) -> (Option<ScenarioConfig>, Option<ScenarioHttpError>) {
    let Some(rule) = matching_scenario(scenarios, bypass, method, url).cloned() else {
        return (None, None);
    };
    let synthetic = if rule.action == "http-error-once" && scenario_used.insert(rule.id.clone()) {
        Some(ScenarioHttpError {
            rule_id: format!("scenario:{}", rule.id),
            status_code: rule.status_code,
            headers: vec![("content-type".to_string(), "text/plain".to_string())],
            body: b"Streamglass scenario: one-time HTTP error".to_vec(),
        })
    } else {
        None
    };
    (Some(rule), synthetic)
}

/// Evaluate an SSE event against an active flow scenario (`lab.py:53-66`).
pub fn on_event(
    scenario: Option<&ScenarioConfig>,
    bypass: bool,
    map_local_id: Option<&str>,
    event_name: Option<&str>,
    sequence: u64,
) -> ScenarioEventDecision {
    if bypass {
        return ScenarioEventDecision::default();
    }
    let Some(rule) = scenario else {
        return ScenarioEventDecision::default();
    };
    let is_context = event_name.is_some_and(|e| e.eq_ignore_ascii_case("context"));
    let mut decision = ScenarioEventDecision::default();
    match rule.action.as_str() {
        "delay-events" => {
            if !is_context && map_local_id.is_none() {
                decision.delay_ms = rule.delay_ms;
            }
        }
        "disconnect-after" => {
            if sequence >= rule.event_count {
                decision.disconnect_after = true;
            }
            if sequence > rule.event_count {
                decision.forward = false;
            }
        }
        "context-only" => {
            decision.forward = is_context;
        }
        _ => {}
    }
    decision
}

/// Build a disabled Map Local fixture from a complete retained capture (`lab.py:70-110`).
pub fn make_fixture(
    record: &CaptureRecord,
    name: Option<&str>,
    timed_sse: bool,
) -> Result<MapLocalRule, CoreError> {
    if record.kind == "tunnel" {
        return Err(CoreError::Validation(
            "Encrypted tunnels cannot become response fixtures".to_string(),
        ));
    }
    let fixture_name = name.unwrap_or("Captured response");
    if fixture_name.trim().is_empty() || fixture_name.chars().count() > 256 {
        return Err(CoreError::Validation(
            "Fixture name must contain 1..256 characters".to_string(),
        ));
    }
    let response = record.response.as_ref().ok_or_else(|| {
        CoreError::Validation("A fixture requires a complete retained response".to_string())
    })?;
    let is_sse = record.is_sse.unwrap_or(false);
    if record.state != "complete"
        || record
            .capture_warning
            .as_deref()
            .is_some_and(|w| !w.is_empty())
        || (response.body_unavailable.unwrap_or(false) && !is_sse)
    {
        return Err(CoreError::Validation(
            "A fixture requires a complete retained response".to_string(),
        ));
    }

    let body_base64 = if is_sse {
        let observed = record
            .sse_diagnostics
            .as_ref()
            .map(|d| d.event_count)
            .unwrap_or(record.event_count);
        if observed as usize != record.events.len() || record.event_count != observed {
            return Err(CoreError::Validation(
                "All observed SSE events must be retained".to_string(),
            ));
        }
        let mut raw_buf = Vec::new();
        for ev in &record.events {
            let Some(raw_text) = ev.raw.as_deref() else {
                return Err(CoreError::Validation(
                    "Complete SSE wire events are unavailable".to_string(),
                ));
            };
            if ev.forwarded == Some(false) {
                continue;
            }
            if let Some(b64) = ev.raw_base64.as_deref() {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|_| {
                        CoreError::Validation(
                            "Complete SSE wire events are unavailable".to_string(),
                        )
                    })?;
                raw_buf.extend_from_slice(&decoded);
            } else {
                raw_buf.extend_from_slice(raw_text.as_bytes());
            }
        }
        base64::engine::general_purpose::STANDARD.encode(&raw_buf)
    } else {
        if response.body_base64.is_empty() && response.size.unwrap_or(0) > 0 {
            return Err(CoreError::Validation(
                "The complete response body is unavailable".to_string(),
            ));
        }
        // Distinguish absent bodyBase64 vs empty body when response has no body_base64 key
        if response.body_base64.is_empty()
            && response.body.is_empty()
            && response.size.is_none()
            && response.encoded_size.is_none()
        {
            return Err(CoreError::Validation(
                "The complete response body is unavailable".to_string(),
            ));
        }
        response.body_base64.clone()
    };

    let status_code = response.status_code.ok_or_else(|| {
        CoreError::Validation("A fixture requires a complete retained response".to_string())
    })?;

    let headers: Vec<(String, String)> = response
        .headers
        .iter()
        .filter(|(k, _)| {
            let lower = k.to_ascii_lowercase();
            if is_sse {
                !matches!(
                    lower.as_str(),
                    "content-encoding" | "content-length" | "transfer-encoding"
                )
            } else {
                !matches!(lower.as_str(), "content-length" | "transfer-encoding")
            }
        })
        .cloned()
        .collect();

    let event_delays_ms = if timed_sse {
        let forwarded_events: Vec<_> = record
            .events
            .iter()
            .filter(|ev| ev.forwarded != Some(false))
            .collect();
        if !is_sse || forwarded_events.is_empty() || forwarded_events.len() > 10_000 {
            return Err(CoreError::Validation(
                "Timed fixtures require 1..10000 retained SSE events".to_string(),
            ));
        }
        let mut previous = record
            .sse_diagnostics
            .as_ref()
            .and_then(|d| d.headers_at)
            .or(forwarded_events[0].received_at)
            .ok_or_else(|| {
                CoreError::Validation("This capture has no event timing information".to_string())
            })?;
        let mut delays = Vec::with_capacity(forwarded_events.len());
        for ev in forwarded_events {
            let current = ev.received_at.ok_or_else(|| {
                CoreError::Validation("This capture has no event timing information".to_string())
            })?;
            if !current.is_finite() || !previous.is_finite() {
                return Err(CoreError::Validation(
                    "This capture has no event timing information".to_string(),
                ));
            }
            let gap = ((current - previous) * 1000.0).round_ties_even().max(0.0) as u64;
            if gap > 60_000 {
                return Err(CoreError::Validation(
                    "Recorded event gap exceeds the 60 second fixture limit".to_string(),
                ));
            }
            delays.push(gap as u32);
            previous = current;
        }
        Some(delays)
    } else {
        None
    };

    Ok(MapLocalRule {
        id: new_uuid(),
        name: fixture_name.trim().to_string(),
        enabled: false,
        method: record.method.clone(),
        pattern: record.url.clone(),
        status_code,
        headers,
        body_base64,
        file_name: None,
        event_delays_ms,
    })
}

/// Validated replay request ready to enter the proxy pipeline (`lab.py:113-132`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedReplayRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Validate `{url, method, headers, bodyBase64}` for single/repeat replay (`lab.py:113-132`).
pub fn validate_replay_message(
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body_base64: &str,
) -> Result<ValidatedReplayRequest, CoreError> {
    if url.chars().count() > 16384
        || method.chars().count() > 64
        || method.eq_ignore_ascii_case("CONNECT")
    {
        return Err(CoreError::Validation(
            "Send requires an HTTP request, not an encrypted tunnel".to_string(),
        ));
    }
    if body_base64.len() > 12 * 1024 * 1024 {
        return Err(CoreError::Validation(
            "Request body exceeds 8 MiB".to_string(),
        ));
    }
    let body = base64::engine::general_purpose::STANDARD
        .decode(body_base64)
        .map_err(|_| CoreError::Validation("Invalid bodyBase64".to_string()))?;
    if body.len() > MAX_BODY {
        return Err(CoreError::Validation(
            "Request body exceeds 8 MiB".to_string(),
        ));
    }

    if headers.len() > 1000 {
        return Err(CoreError::Validation(
            "headers must be an array of [name,value] pairs".to_string(),
        ));
    }
    for (name, val) in headers {
        if !is_http_token(name)
            || val.contains('\r')
            || val.contains('\n')
            || val.contains('\0')
            || !val.chars().all(|c| (c as u32) <= 0xff)
        {
            return Err(CoreError::Validation("Invalid HTTP header".to_string()));
        }
    }
    if !is_http_token(method) {
        return Err(CoreError::Validation("Invalid method".to_string()));
    }
    if url.contains('\r') || url.contains('\n') || url.contains('\0') {
        return Err(CoreError::Validation(
            "URL must be an absolute HTTP(S) URL".to_string(),
        ));
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| CoreError::Validation("URL must be an absolute HTTP(S) URL".to_string()))?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(CoreError::Validation(
            "URL must be an absolute HTTP(S) URL".to_string(),
        ));
    }
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    if netloc.is_empty() {
        return Err(CoreError::Validation(
            "URL must be an absolute HTTP(S) URL".to_string(),
        ));
    }
    if netloc.contains('@') {
        return Err(CoreError::Validation(
            "Pass authentication explicitly in headers".to_string(),
        ));
    }

    let stripped_headers = [
        "host",
        ":authority",
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "te",
        "trailer",
        "upgrade",
    ];
    let mut cleaned: Vec<(String, String)> = headers
        .iter()
        .filter(|(k, _)| {
            let lower = k.to_ascii_lowercase();
            !stripped_headers.contains(&lower.as_str())
        })
        .cloned()
        .collect();
    cleaned.push(("Host".to_string(), netloc.to_string()));
    cleaned.retain(|(k, _)| !k.eq_ignore_ascii_case("content-length"));
    cleaned.push(("content-length".to_string(), body.len().to_string()));

    Ok(ValidatedReplayRequest {
        url: url.to_string(),
        method: method.to_string(),
        headers: cleaned,
        body,
    })
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{HttpMessage, SseDiagnostics, SseEvent};

    fn scenario(action: &str) -> ScenarioConfig {
        ScenarioConfig {
            id: "one".to_string(),
            name: "One".to_string(),
            pattern: "*".to_string(),
            method: "*".to_string(),
            enabled: true,
            action: action.to_string(),
            event_count: 1,
            delay_ms: 250,
            status_code: 503,
        }
    }

    #[test]
    fn http_error_once_fires_once_then_allows_upstream() {
        let rules = vec![scenario("http-error-once")];
        let mut used = HashSet::new();
        let (matched1, err1) = on_request(&rules, &mut used, false, "GET", "https://api.test/a");
        assert!(matched1.is_some());
        assert_eq!(err1.unwrap().status_code, 503);

        let (matched2, err2) = on_request(&rules, &mut used, false, "GET", "https://api.test/a");
        assert!(matched2.is_some());
        assert!(err2.is_none());
    }

    #[test]
    fn context_only_disconnect_and_pause_bypass() {
        let ctx_rule = scenario("context-only");
        assert!(!on_event(Some(&ctx_rule), false, None, Some("data"), 1).forward);
        assert!(on_event(Some(&ctx_rule), false, None, Some("context"), 2).forward);
        assert!(on_event(Some(&ctx_rule), true, None, Some("data"), 3).forward);

        let disc_rule = scenario("disconnect-after");
        let d1 = on_event(Some(&disc_rule), false, None, Some("data"), 1);
        assert!(d1.forward);
        assert!(d1.disconnect_after);
        let d2 = on_event(Some(&disc_rule), false, None, Some("data"), 2);
        assert!(!d2.forward);
        assert!(d2.disconnect_after);
    }

    #[test]
    fn fixture_validation_sse_and_60s_gap_limit() {
        let mut rec = CaptureRecord {
            id: "r1".to_string(),
            kind: "request".to_string(),
            url: "https://example.test/events".to_string(),
            method: "GET".to_string(),
            state: "complete".to_string(),
            is_sse: Some(true),
            event_count: 1,
            events: vec![SseEvent {
                event: Some("message".to_string()),
                data: Some("hi".to_string()),
                id: None,
                retry: None,
                raw: Some("data: edited\n\n".to_string()),
                raw_base64: None,
                dispatch: Some(true),
                sequence: 1,
                received_at: Some(1.0),
                gap_ms: None,
                forwarded: Some(true),
                forwarded_at: None,
                processed_at: None,
                timing_deferred: None,
                extra: Default::default(),
            }],
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![("Content-Type".to_string(), "text/event-stream".to_string())],
                body_unavailable: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let rule = make_fixture(&rec, Some("My SSE"), false).unwrap();
        assert!(!rule.enabled);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&rule.body_base64)
                .unwrap(),
            b"data: edited\n\n"
        );

        rec.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(0.0),
            event_count: 1,
            ..Default::default()
        });
        rec.events[0].received_at = Some(61.0);
        assert!(make_fixture(&rec, None, true).is_err());

        let tunnel = CaptureRecord {
            kind: "tunnel".to_string(),
            ..Default::default()
        };
        assert!(make_fixture(&tunnel, None, false).is_err());
    }

    #[test]
    fn replay_validation_strips_hop_headers_and_rejects_userinfo_or_connect() {
        assert!(validate_replay_message("https://example.test", "CONNECT", &[], "").is_err());
        assert!(
            validate_replay_message("https://user:pass@example.test/x", "GET", &[], "").is_err()
        );
        let validated = validate_replay_message(
            "https://api.example.test:8443/v1?x=1",
            "POST",
            &[
                ("Host".to_string(), "wrong".to_string()),
                ("Connection".to_string(), "keep-alive".to_string()),
                ("X-Custom".to_string(), "ok".to_string()),
            ],
            "aGVsbG8=",
        )
        .unwrap();
        assert_eq!(validated.body, b"hello");
        assert!(
            validated
                .headers
                .iter()
                .any(|(k, v)| k == "Host" && v == "api.example.test:8443")
        );
        assert!(
            !validated
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("connection"))
        );
        assert!(
            validated
                .headers
                .iter()
                .any(|(k, v)| k == "X-Custom" && v == "ok")
        );
    }
}
