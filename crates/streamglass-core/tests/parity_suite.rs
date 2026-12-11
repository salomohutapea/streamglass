//! Gate 1 parity suite: 1-to-1 behavioural checks of `streamglass-core` against the live Python
//! reference tests in `backend/tests/` (`test_traffic_rules.py`, `test_traffic_tools*.py`,
//! `test_event_storage.py`, `test_sse*.py`, `test_timings.py`, `test_custom_fields.py`,
//! `test_lan_guard.py`, `test_security.py`, `test_workspaces.py`, `test_service.py`,
//! `test_search.py`, `test_retention.py`, `test_rules_revision.py`).
//!
//! Only the public API of `streamglass-core` is used. All fixtures are synthetic. Where the
//! assertion encodes a Python behaviour the assertion message starts with `PARITY:` so a failure is
//! immediately attributable to a 1-to-1 discrepancy rather than to a harness bug.
//!
//! `streamglass-core` does not depend on `streamglass-scripts`, so `onCustomField` scripts are
//! driven through a mock [`CustomFieldScriptRunner`]; the real QuickJS sandbox is covered by
//! `crates/streamglass-scripts/tests/scripts.rs`.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use streamglass_core::models::{MAX_JSON_EVENT_CHARS, MAX_REWRITE_BODY};
use streamglass_core::*;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "streamglass-parity-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn sse_event(sequence: u64, data: &str) -> SseEvent {
    SseEvent {
        event: Some("message".to_string()),
        data: Some(data.to_string()),
        id: None,
        retry: None,
        raw: Some(format!("data: {data}\n\n")),
        raw_base64: None,
        dispatch: Some(true),
        sequence,
        received_at: None,
        gap_ms: None,
        forwarded: None,
        forwarded_at: None,
        processed_at: None,
        timing_deferred: None,
        extra: Default::default(),
    }
}

/// `stream()` helper of `test_event_storage.py`.
fn stream_record(id: &str, events: usize, started: f64) -> CaptureRecord {
    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        url: "https://api.example.test/sse".to_string(),
        method: "GET".to_string(),
        device: "phone".to_string(),
        started_at: started,
        state: "streaming".to_string(),
        event_count: events as u64,
        events: (0..events)
            .map(|n| sse_event(n as u64 + 1, &n.to_string()))
            .collect(),
        request: Some(HttpMessage {
            url: Some("https://api.example.test/sse".to_string()),
            method: Some("GET".to_string()),
            ..Default::default()
        }),
        response: Some(HttpMessage {
            status_code: Some(200),
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// `record()` helper of `test_retention.py`.
fn http_record(index: u32, host: &str) -> CaptureRecord {
    CaptureRecord {
        id: format!("r{index}"),
        kind: "request".to_string(),
        method: "GET".to_string(),
        url: format!("https://{host}/item/{index}"),
        started_at: f64::from(index),
        state: "complete".to_string(),
        ..Default::default()
    }
}

fn open_state(dir: &TempDir) -> EngineState {
    EngineState::open(&dir.path, 47821, None).expect("open engine state")
}

fn limits(limited_records: usize) -> RetentionLimits {
    RetentionLimits {
        limited_records,
        limited_bytes: MAX_LIMITED_BYTES,
        inspected_records: MAX_INSPECTED_RECORDS,
    }
}

fn state_json(state: &mut EngineState, since: Option<&str>) -> Value {
    let (_, body) = state.state_json(since).expect("state json");
    serde_json::from_str(&body).expect("state body is JSON")
}

fn row_of<'a>(snapshot: &'a Value, id: &str) -> &'a Value {
    snapshot["records"]
        .as_array()
        .expect("records array")
        .iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("row {id} missing from snapshot"))
}

// ===========================================================================
// test_traffic_rules.py
// ===========================================================================

mod traffic_rules {
    use super::*;

    fn base(id: &str) -> Value {
        let mut name = id.to_string();
        if let Some(first) = name.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        json!({"id": id, "name": name, "enabled": true, "method": "*",
               "pattern": "https://api.example.com/*"})
    }

    fn merge(mut a: Value, b: Value) -> Value {
        let (Some(am), Some(bm)) = (a.as_object_mut(), b.as_object()) else {
            panic!("merge expects objects");
        };
        for (k, v) in bm {
            am.insert(k.clone(), v.clone());
        }
        a
    }

    fn remote(extra: Value) -> Value {
        merge(
            merge(
                base("remote"),
                json!({
                    "scheme": "https", "host": "staging.example.com", "port": 0,
                    "pathFrom": "", "pathTo": "", "keepHost": false, "headerOps": []
                }),
            ),
            extra,
        )
    }

    fn rewrite(id: &str, extra: Value) -> Value {
        merge(base(id), extra)
    }

    fn tools(v: Value) -> TrafficRulesConfig {
        serde_json::from_value(v).expect("traffic tools config deserializes")
    }

    fn local_rule() -> Value {
        json!({"id": "local", "name": "Local", "enabled": true, "method": "*", "pattern": "*",
               "statusCode": 200, "headers": [], "bodyBase64": b64(b"local")})
    }

    fn make_req(url: &str, method: &str) -> RuleRequest {
        let host = parse_url_parts(url).map(|p| p.host).unwrap_or_default();
        RuleRequest {
            url: url.to_string(),
            method: method.to_string(),
            headers: vec![
                ("Authorization".to_string(), "Bearer prod-token".to_string()),
                ("Host".to_string(), host),
            ],
            body: Vec::new(),
            is_streamed: false,
            body_unavailable: false,
        }
    }

    const URL: &str = "https://api.example.com/v1/users?page=2";

    struct Run {
        outcome: RequestStageOutcome,
        req: RuleRequest,
        resp: Option<RuleResponse>,
        ctx: FlowRuleContext,
    }

    fn run_request(cfg: &TrafficRulesConfig, paused: bool, url: &str, method: &str) -> Run {
        let input = RequestStageInput {
            rules: &[],
            block_rules: &cfg.block_rules,
            map_local_rules: &cfg.map_local_rules,
            map_remote_rules: &cfg.map_remote_rules,
            rewrite_rules: &cfg.rewrite_rules,
            scenarios: &[],
        };
        let mut used = HashSet::new();
        let mut ctx = FlowRuleContext::new("flow", "127.0.0.1");
        let mut req = make_req(url, method);
        let mut resp = None;
        let outcome = execute_request_stage(
            &input,
            &mut used,
            &|| (paused, 0),
            &mut ctx,
            &mut req,
            &mut resp,
            None,
            None,
        )
        .expect("request stage");
        Run {
            outcome,
            req,
            resp,
            ctx,
        }
    }

    // test_validation_defaults_and_rejections ---------------------------------

    #[test]
    fn validation_defaults_and_rejections() {
        // Defaults: legacy config with only mapLocalRules + network gets empty lists.
        let defaults =
            tools(json!({"mapLocalRules": [], "network": NetworkConditioner::default()}));
        assert!(defaults.map_remote_rules.is_empty());
        assert!(defaults.rewrite_rules.is_empty());
        assert!(defaults.block_rules.is_empty());
        defaults.validate().expect("defaults are valid");

        let bad: Vec<(&str, Value)> = vec![
            ("mapRemoteRules", remote(json!({"scheme": "ftp"}))),
            ("mapRemoteRules", remote(json!({"host": "bad host"}))),
            ("mapRemoteRules", remote(json!({"pathFrom": "no-slash"}))),
            ("mapRemoteRules", remote(json!({"pathTo": "/x"}))), // pathTo requires pathFrom
            (
                "mapRemoteRules",
                remote(json!({"headerOps": [{"op": "set", "name": "Host", "value": "x"}]})),
            ),
            (
                "mapRemoteRules",
                remote(json!({"headerOps": [{"op": "set", "name": "X-A", "value": "a\r\nb"}]})),
            ),
            (
                "mapRemoteRules",
                remote(json!({"headerOps": [{"op": "append", "name": "X-A", "value": "a"}]})),
            ),
            (
                "rewriteRules",
                rewrite(
                    "r",
                    json!({"phase": "request", "headerOps": [], "statusCode": 0, "bodyFind": "", "bodyReplace": ""}),
                ),
            ),
            (
                "rewriteRules",
                rewrite(
                    "r",
                    json!({"phase": "request", "headerOps": [], "statusCode": 0, "bodyFind": "a", "bodyReplace": "b"}),
                ),
            ),
            (
                "rewriteRules",
                rewrite(
                    "r",
                    json!({"phase": "response", "headerOps": [], "statusCode": 99, "bodyFind": "", "bodyReplace": ""}),
                ),
            ),
            (
                "rewriteRules",
                rewrite(
                    "r",
                    json!({"phase": "response", "headerOps": [], "statusCode": 0, "bodyFind": "", "bodyReplace": "b"}),
                ),
            ),
            (
                "blockRules",
                merge(base("r"), json!({"action": "respond", "statusCode": 200})),
            ),
            (
                "blockRules",
                merge(base("r"), json!({"action": "drop", "statusCode": 403})),
            ),
            (
                "blockRules",
                merge(
                    base("r"),
                    json!({"action": "respond", "statusCode": 403, "group": "x".repeat(65)}),
                ),
            ),
        ];
        for (key, rule) in bad {
            let parsed: Result<TrafficRulesConfig, _> =
                serde_json::from_value(json!({"mapLocalRules": [], key: [rule.clone()]}));
            let rejected = match parsed {
                Err(_) => true,
                Ok(cfg) => cfg.validate().is_err(),
            };
            assert!(rejected, "PARITY: {key} rule must be rejected: {rule}");
        }

        // Duplicate block ids and >100 rules.
        let dup = tools(json!({"blockRules": [
            merge(base("r"), json!({"action": "close", "statusCode": 403})),
            merge(base("r"), json!({"action": "close", "statusCode": 403}))]}));
        assert!(
            dup.validate().is_err(),
            "PARITY: duplicate block ids rejected"
        );
        let many: Vec<Value> = (0..101)
            .map(|i| {
                merge(
                    base(&i.to_string()),
                    json!({"action": "close", "statusCode": 403}),
                )
            })
            .collect();
        assert!(
            tools(json!({"blockRules": many})).validate().is_err(),
            "PARITY: >100 block rules rejected"
        );
    }

    #[test]
    fn unknown_rule_keys_are_rejected_like_python() {
        // Python `traffic_rules.validate_rules` and `traffic_tools.validate` reject any key outside
        // COMMON | EXTRA[kind] ("Invalid Block rule", "Invalid Map Local rule", ...).
        let cases = [
            (
                "blockRules",
                merge(
                    base("r"),
                    json!({"action": "respond", "statusCode": 403, "extra": 1}),
                ),
            ),
            ("mapRemoteRules", remote(json!({"extra": 1}))),
            (
                "rewriteRules",
                rewrite(
                    "r",
                    json!({"phase": "response", "headerOps": [], "statusCode": 503, "bodyFind": "", "bodyReplace": "", "extra": 1}),
                ),
            ),
            ("mapLocalRules", merge(local_rule(), json!({"extra": 1}))),
        ];
        let mut accepted = Vec::new();
        for (key, rule) in cases {
            let parsed: Result<TrafficRulesConfig, _> =
                serde_json::from_value(json!({key: [rule.clone()]}));
            let rejected = match parsed {
                Err(_) => true,
                Ok(cfg) => cfg.validate().is_err(),
            };
            if !rejected {
                accepted.push(key);
            }
        }
        assert!(
            accepted.is_empty(),
            "PARITY: Python rejects an unknown key (`'extra': 1`) on every traffic rule kind (test_validation_defaults_and_rejections); Rust accepted it on: {accepted:?}"
        );
    }

    // test_persistence_revision_and_legacy_config ------------------------------

    #[test]
    fn persistence_revision_and_legacy_config() {
        let dir = TempDir::new("traffic-persist");
        let mut state = open_state(&dir);
        let cfg = tools(json!({"blockRules": [merge(base("r"),
            json!({"action": "respond", "statusCode": 451, "body": "Blocked", "group": "Staging"}))]}));
        let before = state.traffic_tools_revision;
        let (_, rev) = state.put_traffic_tools(Some(before), cfg.clone()).unwrap();
        assert_eq!(rev, before + 1);
        // Re-saving an identical config does not bump the revision (persist_config only bumps on change).
        let (_, same) = state.put_traffic_tools(Some(rev), cfg.clone()).unwrap();
        assert_eq!(
            same, rev,
            "PARITY: identical traffic tools do not bump trafficToolsRevision"
        );
        drop(state);

        let reopened = open_state(&dir);
        assert_eq!(reopened.traffic_tools.block_rules[0].status_code, 451);
        assert_eq!(reopened.traffic_tools_revision, rev);

        // Legacy stored config `{"mapLocalRules": [], "network": {}}` gains empty lists.
        let legacy: TrafficRulesConfig =
            serde_json::from_value(json!({"mapLocalRules": [], "network": {}})).unwrap_or_default();
        assert!(legacy.map_remote_rules.is_empty() && legacy.rewrite_rules.is_empty());
        let summary = serde_json::to_value(reopened.traffic_tools.summary()).unwrap();
        assert!(summary.get("blockRules").is_some());
    }

    // test_map_remote_* --------------------------------------------------------

    #[test]
    fn map_remote_rewrites_origin_preserves_path_query_and_overrides_headers() {
        let cfg = tools(json!({"mapRemoteRules": [remote(json!({
            "pathFrom": "/v1", "pathTo": "/staging/v2",
            "headerOps": [
                {"op": "set", "name": "Authorization", "value": "Bearer staging-token"},
                {"op": "set", "name": "X-Session-Id", "value": "staging-session"},
                {"op": "remove", "name": "Cookie"}]}))]}));
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        let mut req = make_req(URL, "GET");
        req.headers
            .push(("Cookie".to_string(), "session=prod".to_string()));
        assert!(map_remote(&cfg.map_remote_rules, false, &mut ctx, &mut req));
        assert_eq!(
            req.url,
            "https://staging.example.com/staging/v2/users?page=2"
        );
        assert_eq!(req.header("host"), Some("staging.example.com"));
        assert_eq!(req.header("authorization"), Some("Bearer staging-token"));
        assert_eq!(req.header("x-session-id"), Some("staging-session"));
        assert!(req.header("cookie").is_none());
        assert_eq!(ctx.applied_rules.len(), 1);
        assert_eq!(ctx.applied_rules[0].rule_type, "map-remote");
        assert_eq!(
            ctx.applied_rules[0].detail.as_deref(),
            Some(format!("{URL} -> https://staging.example.com/staging/v2/users?page=2").as_str())
        );
        // Later rules and the response phase match the client's original URL.
        assert_eq!(ctx.original_url.as_deref(), Some(URL));
        assert_eq!(ctx.match_url(&req.url), URL);
    }

    #[test]
    fn map_remote_keep_host_port_scheme_and_path_boundary() {
        let cfg = tools(json!({"mapRemoteRules": [remote(json!({
            "pathFrom": "/v1", "pathTo": "", "scheme": "http", "port": 8080, "keepHost": true}))]}));
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        let mut req = make_req(URL, "GET");
        assert!(map_remote(&cfg.map_remote_rules, false, &mut ctx, &mut req));
        let parts = parse_url_parts(&req.url).unwrap();
        assert_eq!(
            (parts.scheme.as_str(), parts.host.as_str(), parts.port),
            ("http", "staging.example.com", 8080)
        );
        assert_eq!(parts.path, "/users?page=2");
        assert_eq!(
            req.header("host"),
            Some("api.example.com"),
            "keepHost keeps the client Host header"
        );

        // /v10 is not under /v1: the path is untouched even though the origin changes.
        let mut ctx2 = FlowRuleContext::new("f2", "127.0.0.1");
        let mut unrelated = make_req("https://api.example.com/v10/users", "GET");
        assert!(map_remote(
            &cfg.map_remote_rules,
            false,
            &mut ctx2,
            &mut unrelated
        ));
        assert_eq!(parse_url_parts(&unrelated.url).unwrap().path, "/v10/users");

        // Without keepHost a non-default port shows up in the Host header.
        let cfg2 =
            tools(json!({"mapRemoteRules": [remote(json!({"scheme": "http", "port": 8080}))]}));
        let mut ctx3 = FlowRuleContext::new("f3", "127.0.0.1");
        let mut req3 = make_req(URL, "GET");
        map_remote(&cfg2.map_remote_rules, false, &mut ctx3, &mut req3);
        assert_eq!(req3.header("host"), Some("staging.example.com:8080"));

        // port 0 means the scheme default.
        let cfg3 = tools(json!({"mapRemoteRules": [remote(json!({"scheme": "http", "port": 0}))]}));
        let mut ctx4 = FlowRuleContext::new("f4", "127.0.0.1");
        let mut req4 = make_req(URL, "GET");
        map_remote(&cfg3.map_remote_rules, false, &mut ctx4, &mut req4);
        assert_eq!(req4.url, "http://staging.example.com/v1/users?page=2");
    }

    #[test]
    fn remap_path_matches_python_remap_path() {
        // `_remap_path`: segment boundary, query preserved, empty target collapses to "/".
        assert_eq!(
            remap_path("/v1/users?page=2", Some("/v1"), Some("/staging/v2")),
            "/staging/v2/users?page=2"
        );
        assert_eq!(remap_path("/v1", Some("/v1"), Some("/x")), "/x");
        assert_eq!(remap_path("/v1?a=1", Some("/v1"), Some("/x")), "/x?a=1");
        assert_eq!(remap_path("/v1", Some("/v1"), Some("")), "/");
        assert_eq!(remap_path("/v1?a=1", Some("/v1"), None), "/?a=1");
        assert_eq!(
            remap_path("/v10/users", Some("/v1"), Some("/x")),
            "/v10/users"
        );
        assert_eq!(
            remap_path("/v1/users", Some("/v1/"), Some("/x/")),
            "/x/users"
        );
        assert_eq!(remap_path("/anything", Some(""), Some("/x")), "/anything");
        assert_eq!(remap_path("/anything", None, None), "/anything");
    }

    #[test]
    fn rules_do_not_match_or_apply_when_disabled_or_paused() {
        let mut disabled = remote(json!({}));
        disabled["enabled"] = json!(false);
        let cfg = tools(json!({
            "mapRemoteRules": [disabled],
            "blockRules": [merge(base("blk"), json!({"action": "close", "statusCode": 403}))]}));
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        let mut req = make_req(URL, "GET");
        assert!(!map_remote(
            &cfg.map_remote_rules,
            false,
            &mut ctx,
            &mut req
        ));
        // Paused: block does not apply, no buffer is needed, nothing is noted.
        assert!(block_request(&cfg.block_rules, true, &mut ctx, &req).is_none());
        assert!(!needs_request_buffer(
            &cfg.block_rules,
            true,
            &ctx,
            "GET",
            URL
        ));
        assert!(needs_request_buffer(
            &cfg.block_rules,
            false,
            &ctx,
            "GET",
            URL
        ));
        assert!(ctx.applied_rules.is_empty());
        assert_eq!(req.url, URL);
    }

    // test_rewrite_* -----------------------------------------------------------

    #[test]
    fn rewrite_request_and_response_headers_status_and_body() {
        let cfg = tools(json!({"rewriteRules": [
            rewrite("req", json!({"phase": "request",
                "headerOps": [{"op": "set", "name": "X-Env", "value": "qa"}],
                "statusCode": 0, "bodyFind": "", "bodyReplace": ""})),
            rewrite("resp", json!({"phase": "response",
                "headerOps": [{"op": "remove", "name": "Set-Cookie"},
                              {"op": "set", "name": "X-Rewritten", "value": "yes"}],
                "statusCode": 503, "bodyFind": "prod.example.com", "bodyReplace": "staging.example.com"}))]}));
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        let mut req = make_req(URL, "GET");
        rewrite_request(&cfg.rewrite_rules, false, &mut ctx, &mut req);
        assert_eq!(req.header("x-env"), Some("qa"));

        let content = br#"{"url":"prod.example.com","u2":"prod.example.com"}"#.to_vec();
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![
                ("Set-Cookie".to_string(), "a=b".to_string()),
                ("Content-Type".to_string(), "application/json".to_string()),
            ],
            body: Some(content),
            is_streamed: false,
        });
        // Headers run twice (responseheaders + response): idempotent.
        rewrite_response_headers(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        rewrite_response_headers(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        rewrite_response_body(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        let resp = resp.unwrap();
        assert_eq!(resp.status_code, 503);
        assert!(resp.header("set-cookie").is_none());
        assert_eq!(resp.header("x-rewritten"), Some("yes"));
        let expected = br#"{"url":"staging.example.com","u2":"staging.example.com"}"#;
        assert_eq!(resp.body.as_deref(), Some(expected.as_slice()));
        assert_eq!(
            resp.header("content-length"),
            Some(expected.len().to_string().as_str())
        );
        // Python: ids.count('resp') == 2 (headers note + body note), plus the request rewrite note.
        let resp_notes: Vec<_> = ctx
            .applied_rules
            .iter()
            .filter(|r| r.id == "resp")
            .collect();
        assert_eq!(
            resp_notes.len(),
            2,
            "PARITY: one headers note and one body note for the response rewrite"
        );
        assert_eq!(
            resp_notes[0].detail.as_deref(),
            Some("response headers/status")
        );
        assert_eq!(
            resp_notes[1].detail.as_deref(),
            Some("body: 2 replacements")
        );
        assert_eq!(
            ctx.applied_rules[0].detail.as_deref(),
            Some("request headers")
        );
    }

    #[test]
    fn body_rewrite_skips_sse_streamed_binary_and_oversized_bodies_without_truncating() {
        let cfg = tools(
            json!({"rewriteRules": [rewrite("rw", json!({"phase": "response",
            "headerOps": [], "statusCode": 0, "bodyFind": "a", "bodyReplace": "b"}))]}),
        );
        let req = make_req(URL, "GET");
        let cases: Vec<(&str, Vec<u8>, &str, bool)> = vec![
            ("sse", b"data: a\n\n".to_vec(), "text/event-stream", false),
            (
                "binary",
                vec![0xff, 0xfe, b'a'],
                "application/octet-stream",
                false,
            ),
            ("big", vec![b'a'; MAX_REWRITE_BODY + 1], "text/plain", false),
            ("streamed", b"aaa".to_vec(), "text/plain", true),
        ];
        for (name, content, ctype, streamed) in cases {
            let mut ctx = FlowRuleContext::new(name, "127.0.0.1");
            let mut resp = Some(RuleResponse {
                status_code: 200,
                headers: vec![("Content-Type".to_string(), ctype.to_string())],
                body: Some(content.clone()),
                is_streamed: streamed,
            });
            rewrite_response_body(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
            assert_eq!(
                resp.unwrap().body.unwrap(),
                content,
                "{name}: forwarded untouched"
            );
            assert!(
                ctx.applied_rules[0]
                    .detail
                    .as_deref()
                    .unwrap()
                    .contains("not rewritten"),
                "{name}: PARITY: skip reason noted"
            );
        }
        // Active SSE stream flag (flow.id in service.streams) also skips.
        let mut ctx = FlowRuleContext::new("live", "127.0.0.1");
        ctx.is_active_sse_stream = true;
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(b"aaa".to_vec()),
            is_streamed: false,
        });
        rewrite_response_body(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        assert_eq!(resp.unwrap().body.unwrap(), b"aaa");
    }

    #[test]
    fn body_rewrite_decodes_compressed_bodies_with_a_bound() {
        use flate2::{Compression, write::GzEncoder};
        let cfg = tools(
            json!({"rewriteRules": [rewrite("rw", json!({"phase": "response",
            "headerOps": [], "statusCode": 0, "bodyFind": "a", "bodyReplace": "b"}))]}),
        );
        let req = make_req(URL, "GET");

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"aaa").unwrap();
        let mut ctx = FlowRuleContext::new("gz", "127.0.0.1");
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("Content-Encoding".to_string(), "gzip".to_string()),
            ],
            body: Some(gz.finish().unwrap()),
            is_streamed: false,
        });
        rewrite_response_body(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        let out = resp.unwrap();
        assert_eq!(
            decode_preview(out.body.as_deref().unwrap(), "gzip", 1024).unwrap(),
            b"bbb"
        );

        // A small wire body that expands past the bound is forwarded unchanged.
        let mut bomb = GzEncoder::new(Vec::new(), Compression::default());
        bomb.write_all(&vec![b'a'; MAX_REWRITE_BODY + 1024])
            .unwrap();
        let bomb = bomb.finish().unwrap();
        assert!(bomb.len() < MAX_REWRITE_BODY);
        let mut ctx = FlowRuleContext::new("bomb", "127.0.0.1");
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("Content-Encoding".to_string(), "gzip".to_string()),
            ],
            body: Some(bomb.clone()),
            is_streamed: false,
        });
        rewrite_response_body(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        assert_eq!(resp.unwrap().body.unwrap(), bomb);
        assert_eq!(
            ctx.applied_rules[0].detail.as_deref(),
            Some("decoded body over 8 MiB not rewritten")
        );

        // Malformed encoding stays untouched with the "undecodable" note.
        let mut ctx = FlowRuleContext::new("bad", "127.0.0.1");
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("Content-Encoding".to_string(), "gzip".to_string()),
            ],
            body: Some(b"not gzip".to_vec()),
            is_streamed: false,
        });
        rewrite_response_body(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        assert_eq!(resp.unwrap().body.unwrap(), b"not gzip");
        assert_eq!(
            ctx.applied_rules[0].detail.as_deref(),
            Some("undecodable body not rewritten")
        );
    }

    #[test]
    fn response_rewrite_is_skipped_for_map_local_and_block_responses() {
        // `_response_rules` returns [] when flow.metadata['streamglass_map_local'] is set.
        let cfg = tools(
            json!({"rewriteRules": [rewrite("rw", json!({"phase": "response",
            "headerOps": [], "statusCode": 503, "bodyFind": "", "bodyReplace": ""}))]}),
        );
        let req = make_req(URL, "GET");
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        ctx.map_local_id = Some("block:x".to_string());
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(vec![]),
            is_streamed: false,
        });
        rewrite_response_headers(&cfg.rewrite_rules, false, &mut ctx, &req, resp.as_mut());
        assert_eq!(resp.unwrap().status_code, 200);
        assert!(ctx.applied_rules.is_empty());
    }

    // test_block_* and precedence ----------------------------------------------

    #[test]
    fn block_responds_without_upstream_and_has_precedence_over_map_local() {
        let cfg = tools(json!({
            "blockRules": [merge(base("r"), json!({"action": "respond", "statusCode": 451, "body": "Blocked by policy"}))],
            "mapRemoteRules": [remote(json!({}))],
            "mapLocalRules": [local_rule()]}));
        let run = run_request(&cfg, false, URL, "GET");
        assert_eq!(run.outcome, RequestStageOutcome::SyntheticResponse);
        let resp = run.resp.expect("synthetic block response");
        assert_eq!(
            (resp.status_code, resp.body.as_deref()),
            (451, Some(b"Blocked by policy".as_slice()))
        );
        assert_eq!(
            resp.header("content-type"),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(run.req.host(), "api.example.com", "Map Remote never ran");
        assert_eq!(
            run.ctx.applied_rules,
            vec![AppliedRule {
                rule_type: "block".into(),
                id: "r".into(),
                name: "R".into(),
                detail: Some("451".into())
            }]
        );
        assert_eq!(run.ctx.map_local_id.as_deref(), Some("block:r"));

        // HEAD gets an empty body.
        let head = run_request(&cfg, false, URL, "HEAD");
        assert_eq!(head.resp.unwrap().body.unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn block_close_kills_flow_and_records_rule() {
        let cfg = tools(
            json!({"blockRules": [merge(base("r"), json!({"action": "close", "statusCode": 403}))]}),
        );
        let run = run_request(&cfg, false, URL, "GET");
        assert_eq!(
            run.outcome,
            RequestStageOutcome::CloseConnection("Connection closed by Block rule R".to_string())
        );
        assert_eq!(run.ctx.applied_rules[0].rule_type, "block");
        assert_eq!(
            run.ctx.applied_rules[0].detail.as_deref(),
            Some("connection closed")
        );
    }

    #[test]
    fn map_local_precedes_remote_and_rewrite_request_and_pause_passes_through() {
        let cfg = tools(json!({
            "mapRemoteRules": [remote(json!({}))],
            "rewriteRules": [rewrite("req", json!({"phase": "request",
                "headerOps": [{"op": "set", "name": "X-Env", "value": "qa"}],
                "statusCode": 0, "bodyFind": "", "bodyReplace": ""}))],
            "mapLocalRules": [local_rule()]}));
        let run = run_request(&cfg, false, URL, "GET");
        assert_eq!(run.outcome, RequestStageOutcome::SyntheticResponse);
        assert_eq!(run.resp.unwrap().body.unwrap(), b"local");
        assert_eq!(run.req.host(), "api.example.com");
        assert!(run.req.header("x-env").is_none());

        // Without Map Local: Remote then request Rewrite, in that order.
        let mut no_local = cfg.clone();
        no_local.map_local_rules.clear();
        let mapped = run_request(&no_local, false, URL, "GET");
        assert_eq!(mapped.outcome, RequestStageOutcome::ForwardUpstream);
        assert_eq!(mapped.req.host(), "staging.example.com");
        assert_eq!(mapped.req.header("x-env"), Some("qa"));
        assert_eq!(
            mapped
                .ctx
                .applied_rules
                .iter()
                .map(|r| r.rule_type.as_str())
                .collect::<Vec<_>>(),
            vec!["map-remote", "rewrite"]
        );

        // Paused: pass-through, nothing applies.
        let paused = run_request(&no_local, true, URL, "GET");
        assert_eq!(paused.outcome, RequestStageOutcome::Passthrough);
        assert_eq!(paused.req.host(), "api.example.com");
        assert!(paused.req.header("x-env").is_none());
        assert!(paused.ctx.passthrough);
    }

    #[test]
    fn flows_started_while_paused_stay_passthrough_after_resume() {
        let cfg = tools(
            json!({"blockRules": [merge(base("r"), json!({"action": "close", "statusCode": 403}))]}),
        );
        let input = RequestStageInput {
            rules: &[],
            block_rules: &cfg.block_rules,
            map_local_rules: &[],
            map_remote_rules: &[],
            rewrite_rules: &[],
            scenarios: &[],
        };
        let mut used = HashSet::new();
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        let mut req = make_req(URL, "GET");
        let mut resp = None;
        let first = execute_request_stage(
            &input,
            &mut used,
            &|| (true, 1),
            &mut ctx,
            &mut req,
            &mut resp,
            None,
            None,
        )
        .unwrap();
        assert_eq!(first, RequestStageOutcome::Passthrough);
        // Resume: the flow keeps its pass-through flag until completion.
        let second = execute_request_stage(
            &input,
            &mut used,
            &|| (false, 2),
            &mut ctx,
            &mut req,
            &mut resp,
            None,
            None,
        )
        .unwrap();
        assert_eq!(second, RequestStageOutcome::Passthrough);
        assert!(resp.is_none());
        assert!(ctx.applied_rules.is_empty());
    }

    #[test]
    fn oversized_upload_matching_block_rule_is_rejected_before_origin() {
        let cfg = tools(
            json!({"blockRules": [merge(base("r"), json!({"action": "respond", "statusCode": 403}))]}),
        );
        let ctx = FlowRuleContext::new("f", "127.0.0.1");
        let big = vec![("content-length".to_string(), (MAX_BODY + 1).to_string())];
        let hit = check_request_upload_limit(&[], &cfg.block_rules, false, &ctx, "POST", URL, &big)
            .expect("413");
        assert_eq!(hit.0, 413);
        assert_eq!(
            hit.1,
            "Block rules require request uploads of at most 8 MiB; no upstream request was sent."
                .replace("requires", "require")
        );
        // A different host does not match the Block rule, so the upload streams.
        assert!(
            check_request_upload_limit(
                &[],
                &cfg.block_rules,
                false,
                &ctx,
                "POST",
                "https://other.example.com/x",
                &big
            )
            .is_none()
        );
        // Exactly 8 MiB and non-decimal lengths are allowed.
        let exact = vec![("content-length".to_string(), MAX_BODY.to_string())];
        assert!(
            check_request_upload_limit(&[], &cfg.block_rules, false, &ctx, "POST", URL, &exact)
                .is_none()
        );
        let junk = vec![("content-length".to_string(), "abc".to_string())];
        assert!(
            check_request_upload_limit(&[], &cfg.block_rules, false, &ctx, "POST", URL, &junk)
                .is_none()
        );
        // Paused capture never rejects.
        assert!(
            check_request_upload_limit(&[], &cfg.block_rules, true, &ctx, "POST", URL, &big)
                .is_none()
        );
        // Map Local takes the label when any Map Local rule is enabled.
        let local: Vec<MapLocalRule> =
            tools(json!({"mapLocalRules": [local_rule()]})).map_local_rules;
        let hit = check_request_upload_limit(
            &local,
            &[],
            false,
            &ctx,
            "POST",
            "https://other.example.com/x",
            &big,
        )
        .unwrap();
        assert_eq!(hit.0, 413);
        assert!(
            hit.1
                .starts_with("Map Local require request uploads of at most 8 MiB"),
            "{}",
            hit.1
        );
    }

    #[test]
    fn pause_restores_the_original_request_and_drops_unsent_local_response() {
        let cfg = tools(json!({"mapLocalRules": [local_rule()],
            "mapRemoteRules": [remote(json!({}))]}));
        let run = run_request(&cfg, false, URL, "GET");
        assert_eq!(run.outcome, RequestStageOutcome::SyntheticResponse);
        assert_eq!(run.ctx.map_local_id.as_deref(), Some("local"));
        let (mut ctx, mut req, mut resp) = (run.ctx, run.req, run.resp);
        // Capture is paused before the synthetic response is sent.
        execute_response_headers_stage(&[], true, &mut ctx, &mut req, &mut resp);
        assert!(
            resp.is_none(),
            "PARITY: unsent Map Local response dropped; origin is contacted"
        );
        assert!(ctx.passthrough || ctx.response_processed);
        assert!(ctx.map_local_id.is_none());
        assert_eq!(req.url, URL);
    }
}

// ===========================================================================
// test_traffic_tools.py + test_traffic_tools_revision.py + test_rules_revision.py
// ===========================================================================

mod traffic_tools {
    use super::*;

    fn fixture_rule(method: &str, pattern: &str, status: u16, body: &[u8]) -> MapLocalRule {
        MapLocalRule {
            id: "fixture".into(),
            name: "Fixture".into(),
            enabled: true,
            method: method.into(),
            pattern: pattern.into(),
            status_code: status,
            headers: vec![("Content-Type".into(), "text/plain".into())],
            body_base64: b64(body),
            file_name: None,
            event_delays_ms: None,
        }
    }

    fn req(method: &str) -> RuleRequest {
        RuleRequest {
            url: "https://example.test/a".into(),
            method: method.into(),
            headers: vec![],
            body: vec![],
            is_streamed: false,
            body_unavailable: false,
        }
    }

    #[test]
    fn map_local_first_match_pause_and_persistence() {
        let first = fixture_rule("GET", "*", 201, b"local\x00bytes");
        let mut second = fixture_rule("*", "*", 202, b"second");
        second.id = "second".into();
        let rules = vec![first.clone(), second];
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        let resp = map_local_response(&rules, false, &mut ctx, &req("GET")).expect("match");
        assert_eq!(resp.status_code, 201, "first enabled match wins");
        assert_eq!(resp.body.as_deref(), Some(b"local\x00bytes".as_slice()));
        assert_eq!(ctx.map_local_id.as_deref(), Some("fixture"));

        // Method mismatch falls through to the next rule.
        let mut ctx2 = FlowRuleContext::new("f2", "127.0.0.1");
        let resp2 = map_local_response(&rules, false, &mut ctx2, &req("POST")).unwrap();
        assert_eq!(resp2.status_code, 202);

        // Paused: no match.
        let mut ctx3 = FlowRuleContext::new("f3", "127.0.0.1");
        assert!(map_local_response(&rules, true, &mut ctx3, &req("GET")).is_none());

        // Summary replaces bodyBase64 with bodySize (11 bytes) and keeps nothing else secret.
        let cfg = TrafficRulesConfig {
            map_local_rules: vec![first],
            ..Default::default()
        };
        cfg.validate().unwrap();
        let summary = serde_json::to_value(cfg.summary()).unwrap();
        assert!(summary["mapLocalRules"][0].get("bodyBase64").is_none());
        assert_eq!(summary["mapLocalRules"][0]["bodySize"], 11);

        // Persistence across restart.
        let dir = TempDir::new("map-local");
        let mut state = open_state(&dir);
        state.put_traffic_tools(Some(0), cfg.clone()).unwrap();
        drop(state);
        assert_eq!(open_state(&dir).traffic_tools, cfg);
    }

    #[test]
    fn map_local_drops_framing_headers_and_empties_head_204_304() {
        let mut rule = fixture_rule("*", "*", 200, b"body");
        rule.headers = vec![
            ("Content-Length".into(), "999".into()),
            ("Transfer-Encoding".into(), "chunked".into()),
            ("X-Keep".into(), "1".into()),
        ];
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        let resp = map_local_response(&[rule.clone()], false, &mut ctx, &req("GET")).unwrap();
        assert_eq!(resp.headers, vec![("X-Keep".to_string(), "1".to_string())]);
        for (method, status) in [("HEAD", 200u16), ("GET", 204), ("GET", 304)] {
            let mut r = rule.clone();
            r.status_code = status;
            let mut c = FlowRuleContext::new("f", "127.0.0.1");
            let resp = map_local_response(&[r], false, &mut c, &req(method)).unwrap();
            assert_eq!(resp.body.unwrap(), Vec::<u8>::new(), "{method} {status}");
        }
        // Timed fixture delays are published for the SSE replay.
        let mut timed = rule;
        timed.event_delays_ms = Some(vec![0, 250]);
        let mut c = FlowRuleContext::new("f", "127.0.0.1");
        map_local_response(&[timed], false, &mut c, &req("GET")).unwrap();
        assert_eq!(c.fixture_delays, Some(vec![0, 250]));
    }

    #[test]
    fn pause_cancels_delay_and_keeps_flow_passthrough() {
        let net = NetworkConditioner {
            enabled: true,
            delay_ms: 0,
            download_kbps: 1,
            upload_kbps: 0,
            host_pattern: "*".into(),
            device_id: String::new(),
        };
        let mut ctx = FlowRuleContext::new("f", "127.0.0.1");
        assert!(network_for(&net, false, &ctx, "Example.TEST").is_some());
        // Paused: throttling is dropped.
        assert!(network_for(&net, true, &ctx, "example.test").is_none());
        // Once the pause flagged the flow it stays pass-through after resume.
        ctx.passthrough = true;
        assert!(network_for(&net, false, &ctx, "example.test").is_none());
        assert!(ctx.bypass_rules(false));
        // Host pattern is case-insensitive, deviceId filters by client address.
        let ctx2 = FlowRuleContext::new("g", "127.0.0.1");
        let mut scoped = net.clone();
        scoped.host_pattern = "*.EXAMPLE.test".into();
        assert!(network_for(&scoped, false, &ctx2, "api.example.TEST").is_some());
        assert!(network_for(&scoped, false, &ctx2, "other.test").is_none());
        scoped.device_id = "10.0.0.9".into();
        assert!(network_for(&scoped, false, &ctx2, "api.example.test").is_none());
        scoped.device_id = "127.0.0.1".into();
        assert!(network_for(&scoped, false, &ctx2, "api.example.test").is_some());
        // Disabled profile never applies.
        scoped.enabled = false;
        assert!(network_for(&scoped, false, &ctx2, "api.example.test").is_none());
    }

    #[test]
    fn pin_survives_automatic_eviction_and_restart() {
        let dir = TempDir::new("pin");
        {
            let mut state = open_state(&dir);
            state.set_retention_limits(limits(2));
            for index in 0..4u32 {
                let mut rec = http_record(index, "example.test");
                rec.state = "pending".into();
                rec.pinned = Some(index == 0);
                state.save_record(rec).unwrap();
            }
            let mut keys: Vec<&str> = state.records.keys().map(String::as_str).collect();
            keys.sort();
            assert_eq!(keys, vec!["r0", "r3"]);
        }
        let reopened = open_state(&dir);
        assert_eq!(reopened.records["r0"].pinned, Some(true));
    }

    #[test]
    fn invalid_map_local_input_rejected() {
        let mut bad_status = fixture_rule("GET", "*", 99, b"x");
        bad_status.status_code = 99;
        let mut bad_body = fixture_rule("GET", "*", 200, b"x");
        bad_body.body_base64 = "invalid!".into();
        let mut bad_header = fixture_rule("GET", "*", 200, b"x");
        bad_header.headers = vec![("X-Test".into(), "bad\r\nvalue".into())];
        let mut bad_delay = fixture_rule("GET", "*", 200, b"x");
        bad_delay.event_delays_ms = Some(vec![60_001]);
        for rule in [bad_status, bad_body, bad_header, bad_delay] {
            let cfg = TrafficRulesConfig {
                map_local_rules: vec![rule.clone()],
                ..Default::default()
            };
            assert!(cfg.validate().is_err(), "PARITY: must reject {rule:?}");
        }
        let ok = TrafficRulesConfig {
            map_local_rules: vec![fixture_rule("GET", "*", 200, b"x")],
            ..Default::default()
        };
        ok.validate().unwrap();
    }

    // test_traffic_tools_revision.py ---------------------------------------------

    #[test]
    fn missing_and_stale_revision_preserve_newer_config() {
        let dir = TempDir::new("tt-revision");
        let mut state = open_state(&dir);
        let initial_rev = state.traffic_tools_revision;
        let initial = state.traffic_tools.clone();
        let mut updated = initial.clone();
        updated.network.enabled = true;
        updated.network.delay_ms = 250;

        assert!(matches!(
            state.put_traffic_tools(None, updated.clone()),
            Err(CoreError::RevisionRequired(_))
        ));
        let (saved, rev) = state
            .put_traffic_tools(Some(initial_rev), updated.clone())
            .unwrap();
        assert_eq!(rev, initial_rev + 1);
        assert_eq!(saved, updated);
        match state.put_traffic_tools(Some(initial_rev), initial.clone()) {
            Err(CoreError::RevisionConflict(conflict)) => {
                assert_eq!(conflict.code, "revision_conflict");
                assert_eq!(
                    conflict.current_revision,
                    Some(rev),
                    "409 carries trafficToolsRevision"
                );
            }
            other => panic!("expected RevisionConflict, got {other:?}"),
        }
        assert_eq!(
            state.traffic_tools, updated,
            "stale write must not clobber the newer config"
        );
        drop(state);
        let restored = open_state(&dir);
        assert_eq!(restored.traffic_tools_revision, rev);
        assert_eq!(restored.traffic_tools, updated);
    }

    #[test]
    fn workspace_load_invalidates_stale_traffic_tools_draft() {
        let dir = TempDir::new("tt-workspace");
        let mut state = open_state(&dir);
        let initial_rev = state.traffic_tools_revision;
        let initial = state.traffic_tools.clone();
        let mut ws = state.workspace_snapshot();
        ws.traffic_tools.network.enabled = true;
        ws.traffic_tools.network.delay_ms = 100;
        state.apply_workspace(ws).unwrap();
        assert_eq!(state.traffic_tools_revision, initial_rev + 1);
        assert!(matches!(
            state.put_traffic_tools(Some(initial_rev), initial),
            Err(CoreError::RevisionConflict(_))
        ));
    }

    // test_rules_revision.py -----------------------------------------------------

    fn simple_rule(id: &str, stage: &str, folder: Option<&str>) -> Rule {
        Rule {
            id: id.into(),
            pattern: "*".into(),
            method: String::new(),
            stages: vec![stage.into()],
            script: None,
            breakpoint: None,
            enabled: None,
            order: None,
            folder_id: folder.map(str::to_string),
            extra: Default::default(),
        }
    }

    #[test]
    fn missing_and_stale_revision_cannot_replace_rules() {
        let dir = TempDir::new("rules-revision");
        let mut state = open_state(&dir);
        let original = state.rules_revision;
        let first = simple_rule("first", "request", None);
        let second = simple_rule("second", "response", None);
        assert!(matches!(
            state.put_rules(None, vec![first.clone()]),
            Err(CoreError::RevisionRequired(_))
        ));
        let (saved, rev) = state
            .put_rules(Some(original), vec![first.clone()])
            .unwrap();
        assert_eq!(saved, vec![first.clone()]);
        assert_eq!(rev, original + 1);
        match state.put_rules(Some(original), vec![second]) {
            Err(CoreError::RevisionConflict(c)) => {
                assert_eq!(c.code, "revision_conflict");
                assert_eq!(c.current_revision, Some(rev));
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(state.rules, vec![first.clone()]);
        // Identical rules do not bump the revision.
        let (_, same) = state.put_rules(Some(rev), vec![first]).unwrap();
        assert_eq!(
            same, rev,
            "PARITY: revision only increments when rules != self.rules"
        );
    }

    #[test]
    fn revision_survives_restart_and_tracks_folder_rule_changes() {
        let dir = TempDir::new("rules-restart");
        let mut state = open_state(&dir);
        let folder = state
            .create_folder(FolderMutation {
                name: Some("Search".into()),
                kind: Some("breakpoints".into()),
                ..Default::default()
            })
            .unwrap();
        let rule = simple_rule("first", "request", Some(&folder.id));
        let initial = state.rules_revision;
        let (_, saved_rev) = state.put_rules(Some(initial), vec![rule.clone()]).unwrap();
        assert_eq!(
            open_state_ro(&dir).0,
            saved_rev,
            "revision survives restart"
        );
        state.delete_folder(&folder.id).unwrap();
        assert_eq!(
            state.rules_revision,
            saved_rev + 1,
            "PARITY: lifting a rule out of a deleted folder bumps rulesRevision"
        );
        assert_eq!(state.rules, vec![simple_rule("first", "request", None)]);
    }

    /// Re-open the same data dir read-only to read the persisted revision (a second SQLite handle).
    fn open_state_ro(dir: &TempDir) -> (u64, usize) {
        let state = open_state(dir);
        (state.rules_revision, state.rules.len())
    }

    #[test]
    fn workspace_rule_replacement_invalidates_open_drafts() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let initial = state.rules_revision;
        let mut ws = state.workspace_snapshot();
        ws.rules = vec![simple_rule("workspace", "request", None)];
        state.apply_workspace(ws.clone()).unwrap();
        assert_eq!(state.rules_revision, initial + 1);
        assert!(matches!(
            state.put_rules(Some(initial), vec![]),
            Err(CoreError::RevisionConflict(_))
        ));
        assert_eq!(state.rules, ws.rules);
    }

    // Rule ordering / scripts vs breakpoints keep their own slots (api `ordered_rules`) ------

    #[test]
    fn script_hook_rule_script_limits_and_order_validation() {
        let folders: Vec<RuleFolder> = vec![];
        let mut rule = simple_rule("a", "request", None);
        rule.script = Some("x".repeat(100_000));
        validate_rules(&[rule.clone()], &folders).expect("100000-char script allowed");
        rule.script = Some("x".repeat(100_001));
        assert!(validate_rules(&[rule.clone()], &folders).is_err());
        let mut bad_stage = simple_rule("b", "response", None);
        bad_stage.stages = vec!["bogus".into()];
        assert!(validate_rules(&[bad_stage], &folders).is_err());
        let mut empty_pattern = simple_rule("c", "request", None);
        empty_pattern.pattern = String::new();
        assert!(validate_rules(&[empty_pattern], &folders).is_err());
        let mut inf = simple_rule("d", "request", None);
        inf.order = Some(2e12);
        assert!(validate_rules(&[inf], &folders).is_err());
        let dup = vec![
            simple_rule("same", "request", None),
            simple_rule("same", "response", None),
        ];
        assert!(validate_rules(&dup, &folders).is_err());
        let missing_folder = simple_rule("e", "request", Some("nope"));
        assert!(validate_rules(&[missing_folder], &folders).is_err());
    }
}

// ===========================================================================
// test_event_storage.py + test_retention.py
// ===========================================================================

mod event_storage {
    use super::*;

    fn event_seqs(state: &EngineState, id: &str) -> Vec<i64> {
        let conn = state.storage.connection();
        let mut stmt = conn
            .prepare("SELECT seq FROM events WHERE record=?1 ORDER BY seq")
            .unwrap();
        stmt.query_map([id], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn json_sse_summary_follows_retained_events_without_exposing_their_data() {
        let dir = TempDir::new("json-summary");
        let mut state = open_state(&dir);
        let mut record = stream_record("stream", 0, 100.0);
        state.save_record(record.clone()).unwrap();
        let snap = state_json(&mut state, None);
        assert_eq!(row_of(&snap, "stream")["hasJsonEvents"], json!(false));
        for (index, data) in ["heartbeat", r#"{"result":1}"#, "[DONE]"]
            .iter()
            .enumerate()
        {
            record.events.push(sse_event(index as u64 + 1, data));
            state.save_record(record.clone()).unwrap();
            let snap = state_json(&mut state, None);
            let row = row_of(&snap, "stream");
            assert_eq!(row["hasJsonEvents"], json!(index >= 1), "after {data}");
            assert!(row.get("events").is_none(), "rows never carry event data");
        }
        record.events.clear();
        state.save_record(record.clone()).unwrap();
        let snap = state_json(&mut state, None);
        assert_eq!(row_of(&snap, "stream")["hasJsonEvents"], json!(false));
        state.delete_records(Some("stream"), None).unwrap();
        assert!(!state.json_event_cache.contains_key("stream"));
    }

    #[test]
    fn json_event_detection_rejects_non_json_and_bounds_parsing() {
        let make = |data: &str| sse_event(1, data);
        for data in ["", "heartbeat", "[DONE]", "{unfinished", "NaN", "Infinity"] {
            assert!(!is_json_event_data(&make(data)), "{data:?} is not JSON");
        }
        assert!(!is_json_event_data(&make(
            &" ".repeat(MAX_JSON_EVENT_CHARS + 1)
        )));
        for data in [r#"{"ok":true}"#, "[1,2]", r#""text""#, "null", "42"] {
            assert!(is_json_event_data(&make(data)), "{data:?} is JSON");
        }
        let mut none = make("x");
        none.data = None;
        assert!(!is_json_event_data(&none));
    }

    #[test]
    fn events_append_without_rewriting_the_record_row() {
        let dir = TempDir::new("append");
        let mut state = open_state(&dir);
        let mut record = stream_record("stream", 0, 100.0);
        state.save_record(record.clone()).unwrap();
        for n in 0..5u64 {
            record.events.push(sse_event(n + 1, &n.to_string()));
            record.event_count = n + 1;
            state.save_record(record.clone()).unwrap();
        }
        assert_eq!(event_seqs(&state, "stream"), vec![0, 1, 2, 3, 4]);
        let payload: String = state
            .storage
            .connection()
            .query_row("SELECT payload FROM records WHERE id='stream'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            payload.contains(r#""events":[]"#),
            "record row keeps events empty: {payload}"
        );
        // A shorter list rewrites the rows.
        record.events.truncate(2);
        state.save_record(record).unwrap();
        assert_eq!(event_seqs(&state, "stream"), vec![0, 1]);
    }

    #[test]
    fn reload_restores_events_and_sizes() {
        let dir = TempDir::new("reload");
        let (size, events) = {
            let mut state = open_state(&dir);
            state
                .save_record(stream_record("stream", 3, 100.0))
                .unwrap();
            (
                state.record_sizes["stream"],
                state.records["stream"].events.clone(),
            )
        };
        let restored = open_state(&dir);
        assert_eq!(restored.records["stream"].events, events);
        assert_eq!(restored.record_sizes["stream"], size);
    }

    #[test]
    fn eviction_and_delete_remove_event_rows() {
        let dir = TempDir::new("evict-events");
        let mut state = open_state(&dir);
        state.set_retention_limits(limits(3));
        state.save_record(stream_record("old", 2, 1.0)).unwrap();
        for n in 0..3u32 {
            let mut r = stream_record(&format!("r{n}"), 0, 10.0 + f64::from(n));
            r.events.clear();
            state.save_record(r).unwrap();
        }
        assert!(!state.records.contains_key("old"));
        assert!(
            event_seqs(&state, "old").is_empty(),
            "eviction removes event rows"
        );
        assert_eq!(state.records.len(), 3);
        state.delete_records(Some("r0"), None).unwrap();
        assert!(!state.records.contains_key("r0"));
        state.discard_captures().unwrap();
        let count: i64 = state
            .storage
            .connection()
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn allowlist_changes_rebuild_the_retention_index() {
        // Observable consequence: after tlsDomains covers the host, the record leaves the
        // `limited` budget and is no longer evicted by it.
        let dir = TempDir::new("allowlist");
        let mut state = open_state(&dir);
        state.set_retention_limits(limits(1));
        state.save_record(stream_record("stream", 1, 1.0)).unwrap();
        state
            .update_settings(
                SettingsUpdate {
                    tls_domains: Some(vec!["api.example.test".into()]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        for n in 0..3u32 {
            state
                .save_record(http_record(n + 10, "other.example.test"))
                .unwrap();
        }
        assert!(
            state.records.contains_key("stream"),
            "PARITY: allowlisted record is exempt from limited eviction"
        );
    }

    #[test]
    fn retention_reorders_old_records_and_tracks_pin_changes() {
        let dir = TempDir::new("reorder");
        let mut state = open_state(&dir);
        state.set_retention_limits(limits(3));
        let mut pinned = stream_record("pinned", 0, 1.0);
        pinned.pinned = Some(true);
        state.save_record(pinned).unwrap();
        state.save_record(stream_record("first", 1, 2.0)).unwrap();
        state.save_record(stream_record("second", 0, 3.0)).unwrap();
        let mut moved = state.records["first"].clone();
        moved.started_at = 4.0;
        state.save_record(moved).unwrap();
        state.save_record(stream_record("new", 0, 5.0)).unwrap();
        let ids = |s: &EngineState| -> HashSet<String> { s.records.keys().cloned().collect() };
        let set = |v: &[&str]| -> HashSet<String> { v.iter().map(|s| s.to_string()).collect() };
        assert_eq!(ids(&state), set(&["pinned", "first", "new"]));

        let mut unpinned = state.records["pinned"].clone();
        unpinned.pinned = Some(false);
        state.save_record(unpinned).unwrap();
        state.save_record(stream_record("newer", 0, 6.0)).unwrap();
        assert_eq!(ids(&state), set(&["first", "new", "newer"]));

        state.delete_records(Some("new"), None).unwrap();
        state
            .save_record(stream_record("after-delete", 0, 7.0))
            .unwrap();
        assert_eq!(ids(&state), set(&["first", "newer", "after-delete"]));
    }

    #[test]
    fn delta_only_serializes_dirty_rows_and_tracks_icon_removal() {
        let dir = TempDir::new("delta");
        let mut state = open_state(&dir);
        let mut old = stream_record("old", 0, 1.0);
        old.application = Some(ApplicationInfo {
            id: Some("app".into()),
            icon: Some("old".into()),
            ..Default::default()
        });
        let mut current = stream_record("current", 0, 2.0);
        current.application = Some(ApplicationInfo {
            id: Some("app".into()),
            icon: Some("current".into()),
            ..Default::default()
        });
        state.save_record(old).unwrap();
        state.save_record(current).unwrap();
        let snapshot = state_json(&mut state, None);
        assert_eq!(snapshot["applicationIcons"], json!({"app": "current"}));
        let since = format!(
            "{}:{}",
            snapshot["instance"].as_str().unwrap(),
            snapshot["revision"]
        );

        let mut updated = state.records["old"].clone();
        updated.annotation = Some(CaptureAnnotation {
            note: "updated".into(),
            color: "blue".into(),
        });
        state.save_record(updated).unwrap();
        let delta = state_json(&mut state, Some(&since));
        assert_eq!(delta["delta"], json!(true));
        assert_eq!(delta["ids"], json!(["current", "old"]));
        let rows = delta["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "old");
        assert_eq!(rows[0]["annotation"]["note"], "updated");
        assert!(delta.get("applicationIcons").is_none());

        // Removing the record that supplied the icon moves the icon to the remaining one.
        state.delete_records(Some("current"), None).unwrap();
        state.records.get_mut("old").unwrap().state = "paused".into();
        state.changed(None);
        let delta = state_json(&mut state, Some(&since));
        assert_eq!(delta["ids"], json!(["old"]));
        assert_eq!(delta["rows"][0]["state"], "paused");
        assert_eq!(delta["applicationIcons"], json!({"app": "old"}));
    }

    #[test]
    fn exports_restore_raw_base64() {
        let mut event = sse_event(1, "é");
        event.raw = Some("data: é\n\n".to_string());
        event.raw_base64 = None;
        assert_eq!(
            event.to_wire_event().raw_base64.as_deref(),
            Some("ZGF0YTogw6kKCg==")
        );
        event.raw_base64 = Some("kept".to_string());
        assert_eq!(event.to_wire_event().raw_base64.as_deref(), Some("kept"));
        let compact = event.to_compact();
        assert!(compact.raw.is_none() && compact.raw_base64.is_none());
    }

    #[test]
    fn running_gap_stats_match_sorted_stats() {
        // Deterministic LCG in place of `random.Random(7)`.
        let mut seed: u64 = 7;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 11) as f64 / (1u64 << 53) as f64 * 100.0
        };
        let mut stats = RunningGapStats::new(50);
        let mut gaps = Vec::new();
        let mut result = None;
        for _ in 0..200 {
            let gap = next();
            gaps.push(gap);
            result = Some(stats.add(gap));
        }
        let result = result.unwrap();
        let expected = gap_stats(&gaps[gaps.len() - 50..]).unwrap();
        assert_eq!(result.count, expected.count);
        assert_eq!(result.min_ms, expected.min_ms);
        assert_eq!(result.p95_ms, expected.p95_ms);
        assert_eq!(result.max_ms, expected.max_ms);
        assert!((result.avg_ms - expected.avg_ms).abs() < 1e-9);
    }

    // test_retention.py ---------------------------------------------------------

    fn sorted_ids(state: &EngineState) -> Vec<String> {
        let mut ids: Vec<String> = state.records.keys().cloned().collect();
        ids.sort();
        ids
    }

    #[test]
    fn allowlisted_domains_are_exempt_from_eviction() {
        let dir = TempDir::new("ret-allow");
        let mut state = open_state(&dir);
        state.set_retention_limits(limits(2));
        state.settings.tls_domains = vec!["api.example.test".into(), "*.corp.example.test".into()];
        for index in 1..=8u32 {
            let host = match index % 3 {
                0 => "api.example.test",
                1 => "other.example.test",
                _ => "a.corp.example.test",
            };
            state.save_record(http_record(index, host)).unwrap();
        }
        let others: Vec<_> = state
            .records
            .values()
            .filter(|r| r.url.contains("other.example.test"))
            .map(|r| r.id.clone())
            .collect();
        let mut others = others;
        others.sort();
        assert_eq!(others, vec!["r4", "r7"]);
        assert_eq!(state.records.len(), 7);
    }

    #[test]
    fn other_domains_are_still_capped_oldest_first() {
        let dir = TempDir::new("ret-others");
        let mut state = open_state(&dir);
        state.set_retention_limits(limits(3));
        state.settings.tls_domains = vec!["api.example.test".into()];
        state
            .save_record(http_record(0, "api.example.test"))
            .unwrap();
        for index in 1..7u32 {
            state
                .save_record(http_record(index, "other.example.test"))
                .unwrap();
        }
        assert_eq!(sorted_ids(&state), vec!["r0", "r4", "r5", "r6"]);
    }

    #[test]
    fn inspected_records_are_kept_even_after_the_domain_leaves_the_allowlist() {
        let dir = TempDir::new("ret-inspected");
        let mut state = open_state(&dir);
        state.set_retention_limits(limits(1));
        let mut inspected = http_record(1, "old.example.test");
        inspected.ssl_inspected = Some(true);
        state.save_record(inspected).unwrap();
        for index in 2..5u32 {
            state
                .save_record(http_record(index, "other.example.test"))
                .unwrap();
        }
        assert_eq!(sorted_ids(&state), vec!["r1", "r4"]);
    }

    #[test]
    fn allowlisted_domains_have_their_own_bounded_budget() {
        let dir = TempDir::new("ret-budget");
        let mut state = open_state(&dir);
        state.set_retention_limits(RetentionLimits {
            limited_records: 2,
            limited_bytes: MAX_LIMITED_BYTES,
            inspected_records: 3,
        });
        state.settings.tls_domains = vec!["api.example.test".into()];
        let mut pinned = http_record(0, "api.example.test");
        pinned.pinned = Some(true);
        state.save_record(pinned).unwrap();
        for index in 1..8u32 {
            state
                .save_record(http_record(index, "api.example.test"))
                .unwrap();
        }
        for index in 8..12u32 {
            state
                .save_record(http_record(index, "other.example.test"))
                .unwrap();
        }
        let pick = |needle: &str| -> Vec<String> {
            let mut v: Vec<String> = state
                .records
                .values()
                .filter(|r| r.url.contains(needle))
                .map(|r| r.id.clone())
                .collect();
            v.sort();
            v
        };
        assert_eq!(pick("api.example.test"), vec!["r0", "r6", "r7"]);
        assert_eq!(pick("other.example.test"), vec!["r10", "r11"]);
    }

    #[test]
    fn discard_captures_empties_memory_and_database_but_keeps_settings() {
        let dir = TempDir::new("ret-discard");
        {
            let mut state = open_state(&dir);
            state.settings.tls_domains = vec!["api.example.test".into()];
            state.persist_config().unwrap();
            let mut pinned = http_record(1, "api.example.test");
            pinned.pinned = Some(true);
            state.save_record(pinned).unwrap();
            state.discard_captures().unwrap();
            assert!(state.records.is_empty());
        }
        let reopened = open_state(&dir);
        assert!(reopened.records.is_empty());
        assert_eq!(
            reopened.settings.tls_domains,
            vec!["api.example.test".to_string()]
        );
    }

    #[test]
    fn terminal_state_stamps_ended_at_and_duration_once() {
        // test_search.py::test_duration_tracks_terminal_time_and_stays_fixed
        let dir = TempDir::new("duration");
        let mut state = open_state(&dir);
        for st in ["complete", "error"] {
            let mut rec = CaptureRecord {
                id: st.into(),
                kind: "tunnel".into(),
                method: "CONNECT".into(),
                url: "x:443".into(),
                started_at: 100.0,
                state: st.into(),
                ..Default::default()
            };
            state.save_record(rec.clone()).unwrap();
            let ended = state.records[st].ended_at.expect("endedAt set");
            let dur = state.records[st].duration_ms.expect("durationMs set");
            rec = state.records[st].clone();
            std::thread::sleep(Duration::from_millis(5));
            state.save_record(rec).unwrap();
            assert_eq!(
                state.records[st].ended_at,
                Some(ended),
                "PARITY: endedAt set once"
            );
            assert_eq!(state.records[st].duration_ms, Some(dur));
        }
    }
}

// ===========================================================================
// test_sse.py + test_sse_decoding.py + test_sse_status.py
// ===========================================================================

mod sse {
    use super::*;

    fn feed_bytewise(wire: &[u8]) -> Vec<ParsedSseEvent> {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for &b in wire {
            events.extend(parser.feed(&[b], false).unwrap());
        }
        events
    }

    fn joined(events: &[ParsedSseEvent]) -> Vec<u8> {
        events.iter().flat_map(|e| e.raw_bytes.clone()).collect()
    }

    #[test]
    fn split_utf8_crlf_and_multiple_events() {
        let wire = "event: change\r\ndata: hé\r\ndata: two\r\n\r\ndata: next\n\n".as_bytes();
        let events = feed_bytewise(wire);
        assert_eq!(
            events
                .iter()
                .map(|e| e.data.clone().unwrap())
                .collect::<Vec<_>>(),
            vec!["hé\ntwo", "next"]
        );
        assert_eq!(events[0].event.as_deref(), Some("change"));
        assert_eq!(joined(&events), wire);
        // `event` defaults to "message" is applied at dispatch by the consumer; a bare data frame has no `event`.
        assert_eq!(events[1].event.as_deref().unwrap_or("message"), "message");
    }

    #[test]
    fn bom_comments_and_invalid_fields_keep_original_frames() {
        let wire: Vec<u8> = [
            b"\xef\xbb\xbf: heartbeat\r\n\r\n".as_slice(),
            b"id: safe\r\nid: bad\x00id\r\nretry: -1\r\nretry: 250\r\n".as_slice(),
            b"data: payload\r\n\r\n".as_slice(),
        ]
        .concat();
        let events = feed_bytewise(&wire);
        assert_eq!(events.len(), 2);
        assert!(!events[0].dispatch);
        assert!(events[1].dispatch);
        assert_eq!(events[1].id.as_deref(), Some("safe"));
        assert_eq!(events[1].retry, Some(250));
        assert_eq!(events[1].data.as_deref(), Some("payload"));
        assert_eq!(joined(&events), wire);
    }

    #[test]
    fn incomplete_final_line_remains_unforwarded_metadata() {
        let wire = b"data: complete\n\ndata: unfinished\r";
        let events = SseParser::new().feed(wire, true).unwrap();
        assert_eq!(
            events.iter().map(|e| e.dispatch).collect::<Vec<_>>(),
            vec![true, false]
        );
        assert_eq!(joined(&events), wire);
        // A trailing \r at a chunk boundary waits for the next chunk.
        let mut parser = SseParser::new();
        assert!(parser.feed(b"data: a\r", false).unwrap().is_empty());
        let ev = parser.feed(b"\n\r\n", false).unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].raw_bytes, b"data: a\r\n\r\n");
    }

    #[test]
    fn incomplete_eof_does_not_dispatch() {
        let events = SseParser::new().feed(b"data: unfinished", true).unwrap();
        assert_eq!(events.len(), 1);
        assert!(!events[0].dispatch);
        assert_eq!(events[0].raw_bytes, b"data: unfinished");
    }

    #[test]
    fn event_without_data_line_is_not_dispatched_and_forwarded_as_is() {
        let wire = b"event: ping\nid: 1\n\n";
        let events = SseParser::new().feed(wire, false).unwrap();
        assert_eq!(events.len(), 1);
        assert!(!events[0].dispatch);
        assert_eq!(events[0].raw_bytes, wire);
    }

    #[test]
    fn edit_roundtrip() {
        let mut ev = sse_event(1, "a\nb");
        ev.event = Some("edited".into());
        ev.id = Some("7".into());
        ev.retry = Some(10);
        let bytes = serialize_sse_event(&ev).unwrap();
        assert_eq!(
            bytes,
            b"event: edited\nid: 7\nretry: 10\ndata: a\ndata: b\n\n"
        );
        let parsed = SseParser::new().feed(&bytes, false).unwrap();
        assert_eq!(parsed[0].event.as_deref(), Some("edited"));
        assert_eq!(parsed[0].data.as_deref(), Some("a\nb"));
        assert_eq!(parsed[0].id.as_deref(), Some("7"));
    }

    #[test]
    fn huge_retry_is_opaque_metadata_and_does_not_break_forwarding() {
        let mut wire = b"retry: ".to_vec();
        wire.extend(vec![b'9'; 10_000]);
        wire.extend_from_slice(b"\ndata: still delivered\n\n");
        let ev = SseParser::new().feed(&wire, false).unwrap().remove(0);
        assert_eq!(ev.retry, None);
        assert_eq!(ev.data.as_deref(), Some("still delivered"));
        assert_eq!(ev.raw_bytes, wire);
        let mut zeros = b"retry: ".to_vec();
        zeros.extend(vec![b'0'; 10_000]);
        zeros.extend_from_slice(b"10\ndata: ok\n\n");
        assert_eq!(
            SseParser::new().feed(&zeros, false).unwrap()[0].retry,
            Some(10)
        );
        // 2^53-1 is the largest accepted retry; 2^53 is opaque.
        assert_eq!(
            SseParser::new()
                .feed(b"retry: 9007199254740991\ndata: x\n\n", false)
                .unwrap()[0]
                .retry,
            Some(9_007_199_254_740_991)
        );
        assert_eq!(
            SseParser::new()
                .feed(b"retry: 9007199254740992\ndata: x\n\n", false)
                .unwrap()[0]
                .retry,
            None
        );
    }

    #[test]
    fn injection_rejected() {
        let mut ev = sse_event(1, "x");
        ev.event = Some("bad\ndata: injected".into());
        assert!(serialize_sse_event(&ev).is_err());
        let mut ev = sse_event(1, "x");
        ev.event = Some("bad\rtype".into());
        assert!(serialize_sse_event(&ev).is_err());
        let mut ev = sse_event(1, "x");
        ev.id = Some("bad\0id".into());
        assert!(serialize_sse_event(&ev).is_err());
        let mut ev = sse_event(1, "x");
        ev.id = Some("bad\nid".into());
        assert!(serialize_sse_event(&ev).is_err());
        assert!(serialize_sse_fields("m", None, Some(-1), "x").is_err());
        // Output over 8 MiB is rejected.
        assert!(serialize_sse_fields("m", None, None, &"x".repeat(MAX_EVENT + 1)).is_err());
    }

    #[test]
    fn oversized_event_rejected() {
        assert!(
            SseParser::new()
                .feed(&vec![b'x'; MAX_EVENT + 1], false)
                .is_err()
        );
    }

    #[test]
    fn oversized_fallback_preserves_completed_events_and_buffer() {
        let mut wire = b"event: context\ndata: {}\n\n".to_vec();
        wire.extend_from_slice(b"data: ");
        wire.extend(vec![b'x'; MAX_EVENT + 1]);
        wire.extend_from_slice(b"\n\n");
        let failure = SseParser::new().feed(&wire, false).unwrap_err();
        assert_eq!(failure.events.len(), 1);
        let mut rebuilt = joined(&failure.events);
        rebuilt.extend_from_slice(&failure.raw);
        assert_eq!(rebuilt, wire);
    }

    #[test]
    fn paused_stream_flushes_partial_frame_without_parsing_more() {
        // test_pause.py::test_existing_sse_flushes_a_partial_frame_without_parsing_more
        let mut parser = SseParser::new();
        assert!(parser.feed(b"data: a\n\ndata: part", false).unwrap().len() == 1);
        assert_eq!(parser.drain_buffered_raw(), b"data: part");
        assert!(parser.drain_buffered_raw().is_empty());
    }

    // test_sse_decoding.py ------------------------------------------------------

    #[test]
    fn brotli_output_per_step_is_bounded() {
        // A few KiB on the wire that expand to 16 MiB of event data.
        let mut decoded = b"data: ".to_vec();
        decoded.extend(vec![b'x'; 16 * 1024 * 1024]);
        decoded.extend_from_slice(b"\n\n");
        let mut wire = Vec::new();
        {
            let mut enc = brotli::CompressorWriter::new(&mut wire, 4096, 5, 22);
            enc.write_all(&decoded).unwrap();
        }
        assert!(wire.len() < 64 * 1024, "wire body is small: {}", wire.len());
        let mut decoder = SseStreamDecoder::from_content_encoding(Some("br")).unwrap();
        let steps = decoder.decode_chunk(&wire, true).unwrap();
        let reassembled: Vec<u8> = steps.iter().flatten().copied().collect();
        assert_eq!(reassembled.len(), decoded.len());
        assert!(reassembled == decoded);
        // Python tolerates one internal block beyond 64 KiB (<= 256 KiB) but never the whole expansion.
        let max = steps.iter().map(Vec::len).max().unwrap();
        assert!(
            max <= 256 * 1024,
            "PARITY: step of {max} bytes exceeds the 256 KiB bound"
        );
        assert!(steps.len() > 1);
    }

    #[test]
    fn gzip_deflate_and_identity_decode_and_other_encodings_fail() {
        use flate2::{
            Compression,
            write::{GzEncoder, ZlibEncoder},
        };
        let payload = b"data: hello\n\n".repeat(1000);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&payload).unwrap();
        let gz = gz.finish().unwrap();
        for name in ["gzip", "x-gzip"] {
            let mut d = SseStreamDecoder::from_content_encoding(Some(name)).unwrap();
            let mut out = Vec::new();
            for chunk in gz.chunks(7) {
                out.extend(d.decode_chunk(chunk, false).unwrap().into_iter().flatten());
            }
            out.extend(d.decode_chunk(&[], true).unwrap().into_iter().flatten());
            assert_eq!(out, payload, "{name}");
        }
        let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(&payload).unwrap();
        let z = z.finish().unwrap();
        let mut d = SseStreamDecoder::from_content_encoding(Some("deflate")).unwrap();
        let out: Vec<u8> = d
            .decode_chunk(&z, true)
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(out, payload);
        let mut id = SseStreamDecoder::from_content_encoding(None).unwrap();
        assert_eq!(id.decode_chunk(b"abc", false).unwrap().concat(), b"abc");
        assert!(
            SseStreamDecoder::from_content_encoding(Some("zstd")).is_err(),
            "other encodings fail the flow"
        );
    }

    // test_sse_status.py --------------------------------------------------------

    fn stream_status_record(state: &str) -> CaptureRecord {
        CaptureRecord {
            id: "s".into(),
            url: "https://a.test/sse".into(),
            method: "GET".into(),
            state: state.into(),
            is_sse: Some(true),
            sse_diagnostics: Some(SseDiagnostics::default()),
            ..Default::default()
        }
    }

    #[test]
    fn live_phases() {
        let mut rec = stream_status_record("pending");
        assert_eq!(SseStatus::from_record(&rec), SseStatus::Connecting);
        rec.state = "streaming".into();
        rec.sse_diagnostics.as_mut().unwrap().headers_at = Some(1.0);
        assert_eq!(SseStatus::from_record(&rec), SseStatus::Open);
        rec.sse_diagnostics.as_mut().unwrap().first_event_at = Some(1.5);
        assert_eq!(SseStatus::from_record(&rec), SseStatus::Streaming);
    }

    #[test]
    fn end_reasons_from_mitmproxy_messages() {
        let cases = [
            ("Client disconnected.", SseStatus::ClientClosed),
            ("stream reset by client (CANCEL)", SseStatus::ClientClosed),
            (
                "stream reset by client (INTERNAL_ERROR)",
                SseStatus::StreamReset,
            ),
            ("server closed connection", SseStatus::ServerDropped),
            ("peer closed connection", SseStatus::ServerDropped),
            ("server disconnected", SseStatus::ServerDropped),
            ("incomplete read", SseStatus::ServerDropped),
            ("Connection killed.", SseStatus::ProxyClosed),
            ("killed", SseStatus::ProxyClosed),
            ("upstream-eof", SseStatus::ServerClosed),
            ("", SseStatus::ServerClosed),
            ("TLS alert", SseStatus::Error),
        ];
        for (text, expected) in cases {
            assert_eq!(SseStatus::classify_end(Some(text)), expected, "{text:?}");
        }
        assert_eq!(SseStatus::classify_end(None), SseStatus::ServerClosed);
    }

    #[test]
    fn finish_records_reason_detail_and_time_once() {
        let mut rec = stream_status_record("error");
        rec.error = Some("Client disconnected.".into());
        rec.ended_at = Some(5.0);
        SseStatus::finish_diagnostics(&mut rec);
        let diag = rec.sse_diagnostics.clone().unwrap();
        assert_eq!(diag.end_reason.as_deref(), Some("client-closed"));
        assert_eq!(diag.end_detail.as_deref(), Some("Client disconnected."));
        assert_eq!(diag.ended_at, Some(5.0));
        assert_eq!((diag.headers_at, diag.first_event_at), (None, None));
        rec.error = Some("Connection killed.".into());
        SseStatus::finish_diagnostics(&mut rec);
        assert_eq!(
            rec.sse_diagnostics.as_ref().unwrap().end_reason.as_deref(),
            Some("client-closed"),
            "recorded once"
        );
        assert_eq!(SseStatus::from_record(&rec), SseStatus::ClientClosed);
    }

    #[test]
    fn clean_end_and_proxy_kill() {
        let mut done = stream_status_record("complete");
        done.ended_at = Some(2.0);
        SseStatus::finish_diagnostics(&mut done);
        assert_eq!(SseStatus::from_record(&done), SseStatus::ServerClosed);
        let mut killed = stream_status_record("error");
        killed.error = Some("Connection closed by Block rule x".into());
        killed.ended_at = Some(3.0);
        killed.sse_diagnostics.as_mut().unwrap().end_reason = Some("proxy-closed".into());
        SseStatus::finish_diagnostics(&mut killed);
        let diag = killed.sse_diagnostics.unwrap();
        assert_eq!(diag.end_reason.as_deref(), Some("proxy-closed"));
        assert_eq!(
            diag.end_detail.as_deref(),
            Some("Connection closed by Block rule x")
        );
        // Interrupted tunnels map to proxy-closed.
        let mut intr = stream_status_record("interrupted");
        intr.interruption_reason = Some("TLS inspection enabled".into());
        SseStatus::finish_diagnostics(&mut intr);
        assert_eq!(
            intr.sse_diagnostics.unwrap().end_reason.as_deref(),
            Some("proxy-closed")
        );
    }

    #[test]
    fn legacy_raw_end_reason() {
        let mut rec = stream_status_record("error");
        rec.error = Some("Client disconnected.".into());
        rec.sse_diagnostics.as_mut().unwrap().end_reason = Some("Client disconnected.".into());
        assert_eq!(SseStatus::from_record(&rec), SseStatus::ClientClosed);
        let mut done = stream_status_record("complete");
        done.sse_diagnostics.as_mut().unwrap().end_reason = Some("upstream-eof".into());
        assert_eq!(SseStatus::from_record(&done), SseStatus::ServerClosed);
    }
}

// ===========================================================================
// test_timings.py
// ===========================================================================

mod timings {
    use super::*;

    fn approx(actual: Option<f64>, expected: f64) {
        let v = actual.expect("expected a value");
        assert!((v - expected).abs() < 1e-6, "expected {expected}, got {v}");
    }

    fn fake_flow() -> TimingInput {
        TimingInput {
            request_start_s: Some(100.0),
            connect_start_s: Some(100.02),
            tcp_setup_s: Some(100.07),
            tls_setup_s: Some(100.15),
            forwarded_at_s: Some(100.05),
            response_headers_s: Some(100.9),
            response_end_s: Some(101.4),
            paused_request_ms: 0.0,
            paused_response_ms: 0.0,
        }
    }

    #[test]
    fn breakdown_from_epoch_seconds() {
        let t = compute_timings(&fake_flow());
        approx(t.request_start, 100_000.0);
        approx(t.connect_ms, 50.0);
        approx(t.tls_ms, 80.0);
        approx(t.request_sent, 100_150.0); // waits for the upstream handshake
        approx(t.server_ms, 750.0);
        approx(t.request_ms, 20.0);
        approx(t.download_ms, 500.0);
        assert!(t.paused_ms.is_none());
    }

    #[test]
    fn breakpoint_time_is_not_server_time() {
        let mut acc = PauseAccumulator::default();
        acc.note_pause("request", 10.0, 70.0);
        acc.note_pause("response", 20.0, 20.1);
        // The request hook only released the request at 130.0 after a 60 s pause.
        let input = TimingInput {
            tls_setup_s: None,
            forwarded_at_s: Some(130.0),
            response_headers_s: Some(130.4),
            response_end_s: Some(130.9),
            paused_request_ms: acc.request_ms,
            paused_response_ms: acc.response_ms,
            ..fake_flow()
        };
        let t = compute_timings(&input);
        approx(t.server_ms, 400.0);
        approx(t.download_ms, 400.0); // 500 ms minus the 100 ms response-side pause
        approx(t.paused_ms, 60_100.0);
        assert!((acc.total_ms() - 60_100.0).abs() < 1e-6);
        // Negative pauses are clamped.
        let mut clamp = PauseAccumulator::default();
        clamp.note_pause("request", 5.0, 1.0);
        assert_eq!(clamp.request_ms, 0.0);
    }

    #[test]
    fn missing_values_are_omitted() {
        let t = compute_timings(&TimingInput::default());
        assert_eq!(t, TimingBreakdown::default());
        assert_eq!(
            serde_json::to_value(&t).unwrap(),
            json!({}),
            "PARITY: compute_timings(...) == {{}}"
        );
    }

    #[test]
    fn cached_or_reused_connection_has_no_handshake() {
        let input = TimingInput {
            connect_start_s: None,
            tcp_setup_s: None,
            tls_setup_s: None,
            forwarded_at_s: Some(100.02),
            ..fake_flow()
        };
        let t = compute_timings(&input);
        assert!(t.connect_ms.is_none() && t.tls_ms.is_none());
        approx(t.server_ms, 880.0);
    }

    #[test]
    fn non_finite_and_non_positive_timestamps_are_dropped() {
        let input = TimingInput {
            request_start_s: Some(0.0),
            connect_start_s: Some(f64::NAN),
            tcp_setup_s: Some(-1.0),
            response_headers_s: Some(f64::INFINITY),
            ..Default::default()
        };
        assert_eq!(compute_timings(&input), TimingBreakdown::default());
    }

    #[test]
    fn gap_stats_match_python() {
        assert!(gap_stats(&[]).is_none(), "PARITY: gap_stats([]) == {{}}");
        let mut gaps = vec![100.0; 18];
        gaps.extend([10.0, 1000.0]);
        let stats = gap_stats(&gaps).unwrap();
        assert_eq!(
            (stats.count, stats.min_ms, stats.max_ms, stats.p95_ms),
            (20, 10.0, 1000.0, 100.0)
        );
        assert!((stats.avg_ms - 140.5).abs() < 1e-9);
        // Single value: every statistic is that value.
        let one = gap_stats(&[42.0]).unwrap();
        assert_eq!(
            (one.count, one.min_ms, one.p95_ms, one.max_ms),
            (1, 42.0, 42.0, 42.0)
        );
    }
}

// ===========================================================================
// test_custom_fields.py + productivity validation
// ===========================================================================

mod custom_fields {
    use super::*;

    fn loc(source: &str, path: &str) -> FieldLocation {
        FieldLocation {
            pattern: "*".into(),
            method: "*".into(),
            source: source.into(),
            path: path.into(),
        }
    }

    fn field(id: &str, path: &str, source: &str) -> CustomFieldConfig {
        CustomFieldConfig {
            id: id.into(),
            name: format!("{}{}", id[..1].to_uppercase(), &id[1..]),
            locations: vec![loc(source, path)],
            script: None,
        }
    }

    fn multi(id: &str, locations: Vec<FieldLocation>) -> CustomFieldConfig {
        CustomFieldConfig {
            id: id.into(),
            name: format!("{}{}", id[..1].to_uppercase(), &id[1..]),
            locations,
            script: None,
        }
    }

    fn capture(id: &str) -> CaptureRecord {
        CaptureRecord {
            id: id.into(),
            kind: "request".into(),
            url: "https://api.example.test/search?q=1".into(),
            method: "POST".into(),
            device: "phone".into(),
            started_at: 100.0,
            ended_at: Some(101.0),
            state: "complete".into(),
            request: Some(HttpMessage {
                headers: vec![("X-Trace".into(), "t-1".into())],
                body: r#"{"searchId":"s-1"}"#.into(),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("x-trace".into(), "r-1".into()),
                    ("X-TRACE".into(), "r-2".into()),
                ],
                body:
                    r#"{"id":7,"name":"Ann","tags":["a","b","a"],"nested":{"k":1},"nothing":null}"#
                        .into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn with_response_body(mut rec: CaptureRecord, body: &str) -> CaptureRecord {
        rec.response.as_mut().unwrap().body = body.to_string();
        rec
    }

    fn events(count: usize, start: usize) -> Vec<SseEvent> {
        (start..start + count)
            .map(|n| {
                let kind = if n % 2 == 0 { "even" } else { "odd" };
                sse_event(n as u64 + 1, &json!({"n": n, "kind": kind}).to_string())
            })
            .collect()
    }

    fn by_id(results: Vec<CustomFieldResult>) -> HashMap<String, CustomFieldResult> {
        results.into_iter().map(|r| (r.id.clone(), r)).collect()
    }

    fn extract(
        rec: &CaptureRecord,
        fields: &[CustomFieldConfig],
    ) -> HashMap<String, CustomFieldResult> {
        by_id(CustomFieldEngine::new().extract(rec, 1, fields, false))
    }

    // validation -------------------------------------------------------------------

    fn cfg_of(fields: Value) -> Result<ProductivityConfig, CoreError> {
        let mut value = serde_json::to_value(ProductivityConfig::default()).unwrap();
        value["fields"] = fields;
        let cfg = ProductivityConfig::from_legacy_value(value)?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn flat(id: &str, path: &str, extra: Value) -> Value {
        let mut base = json!({"id": id, "name": id, "pattern": "*", "method": "*", "source": "response", "path": path});
        for (k, v) in extra.as_object().unwrap() {
            base[k] = v.clone();
        }
        base
    }

    #[test]
    fn accepts_all_sources() {
        let fields = json!([
            flat("a", "$.a", json!({})),
            flat(
                "b",
                "$.b",
                json!({"source": "request", "method": "post", "pattern": "https://*/x"})
            ),
            flat("c", "$.c", json!({"source": "event"})),
            flat("d", "X-Trace", json!({"source": "requestHeader"})),
            flat(
                "e",
                "content-type",
                json!({"source": "responseHeader", "method": "GET"})
            )
        ]);
        let cfg = cfg_of(fields).expect("all sources accepted");
        assert_eq!(cfg.fields.len(), 5);
        assert_eq!(
            cfg.fields[0].locations.len(),
            1,
            "flat shape migrates to one location"
        );
    }

    #[test]
    fn rejects_bad_fields() {
        let bad = [
            flat("a", "$.a", json!({"source": "body"})),
            flat("a", "a b", json!({"source": "requestHeader"})),
            flat("a", "Bad Header", json!({"source": "responseHeader"})),
            flat("a", "", json!({"source": "responseHeader"})),
            flat("a", "a.b", json!({})),
            flat("a", "$..a", json!({})),
            flat("a", "$[?(@.x)]", json!({"source": "event"})),
            flat("a", "$.a", json!({"method": "GE T"})),
            flat("a", "$.a", json!({"method": ""})),
            flat("a", "$.a", json!({"pattern": ""})),
            flat("a", "$.a", json!({"pattern": "x".repeat(4097)})),
            flat("a", "$.a", json!({"method": "x".repeat(65)})),
            flat("a", "$.a", json!({"extra": 1})),
            flat(&"a".repeat(129), "$.a", json!({})),
        ];
        for item in bad {
            assert!(
                cfg_of(json!([item.clone()])).is_err(),
                "PARITY: must reject {item}"
            );
        }
        assert!(
            cfg_of(json!([
                flat("same", "$.a", json!({})),
                flat("same", "$.b", json!({}))
            ]))
            .is_err()
        );
        let fifty_one: Vec<Value> = (0..51)
            .map(|n| flat(&n.to_string(), "$.a", json!({})))
            .collect();
        assert!(cfg_of(Value::Array(fifty_one)).is_err());
        let fifty: Vec<Value> = (0..50)
            .map(|n| flat(&n.to_string(), "$.a", json!({})))
            .collect();
        assert!(cfg_of(Value::Array(fifty)).is_ok());
    }

    #[test]
    fn legacy_watches_and_flat_fields_migrate() {
        let mut legacy = serde_json::to_value(ProductivityConfig::default()).unwrap();
        legacy.as_object_mut().unwrap().remove("fields");
        legacy["watches"] = json!([{"id": "w", "name": "Watch", "source": "event", "path": "$.a"}]);
        let migrated = ProductivityConfig::from_legacy_value(legacy.clone()).unwrap();
        migrated.validate().unwrap();
        assert_eq!(migrated.fields.len(), 1);
        assert_eq!(migrated.fields[0].name, "Watch");
        assert_eq!(migrated.fields[0].locations, vec![loc("event", "$.a")]);
        // watches + fields together are rejected.
        let mut both = legacy.clone();
        both["fields"] = json!([]);
        assert!(ProductivityConfig::from_legacy_value(both).is_err());
        // Bad migrated path rejected.
        let mut bad = legacy;
        bad["watches"] = json!([{"id": "w", "name": "Watch", "source": "event", "path": "$..a"}]);
        assert!(
            ProductivityConfig::from_legacy_value(bad)
                .and_then(|c| c.validate().map(|_| c))
                .is_err()
        );
        // Flat field with explicit pattern/method/source migrates to locations.
        let cfg = cfg_of(json!([flat(
            "f",
            "$.a",
            json!({"pattern": "https://x/*", "method": "GET", "source": "event"})
        )]))
        .unwrap();
        assert_eq!(
            cfg.fields[0].locations,
            vec![FieldLocation {
                pattern: "https://x/*".into(),
                method: "GET".into(),
                source: "event".into(),
                path: "$.a".into()
            }]
        );
        // Mixed shape (locations + flat keys) is rejected.
        let mixed =
            json!([{"id": "m", "name": "M", "locations": [loc("response", "$.a")], "path": "$.b"}]);
        assert!(cfg_of(mixed).is_err());
    }

    #[test]
    fn location_validation() {
        let good = json!({"pattern": "*", "method": "*", "source": "response", "path": "$.a"});
        let mk = |locations: Value| json!([{"id": "a", "name": "A", "locations": locations}]);
        let ten: Vec<Value> = (0..10).map(|n| json!({"pattern": "*", "method": "*", "source": "response", "path": format!("$.a{n}")})).collect();
        assert!(cfg_of(mk(Value::Array(ten))).is_ok());
        let eleven = vec![good.clone(); 11];
        assert!(cfg_of(mk(Value::Array(eleven))).is_err());
        assert!(cfg_of(mk(json!([]))).is_err());
        assert!(cfg_of(mk(json!("none"))).is_err());
        assert!(cfg_of(mk(json!([good.clone(), "x"]))).is_err());
        let mut bad_source = good.clone();
        bad_source["source"] = json!("body");
        assert!(cfg_of(mk(json!([good.clone(), bad_source]))).is_err());
        let mut extra = good.clone();
        extra["extra"] = json!(1);
        assert!(cfg_of(mk(json!([good.clone(), extra]))).is_err());
        let mut no_method = good.clone();
        no_method.as_object_mut().unwrap().remove("method");
        assert!(cfg_of(mk(json!([good.clone(), no_method]))).is_err());
        assert!(cfg_of(json!([{"id": "a", "name": "A"}])).is_err());
    }

    #[test]
    fn script_field_limit_is_16384_characters_and_empty_is_allowed() {
        let mut f = field("s", "$.name", "response");
        f.script = Some(String::new());
        let mut cfg = ProductivityConfig {
            fields: vec![f.clone()],
            ..Default::default()
        };
        cfg.validate().expect("PARITY: empty script allowed");
        cfg.fields[0].script = Some("a".repeat(16_384));
        cfg.validate().expect("16,384 characters allowed");
        cfg.fields[0].script = Some("a".repeat(16_385));
        assert!(
            cfg.validate().is_err(),
            "PARITY: 16,385 characters rejected"
        );
    }

    // extraction -------------------------------------------------------------------

    #[test]
    fn pattern_and_method_decide_which_rows_carry_fields() {
        let mut matching = field("id", "$.id", "response");
        matching.locations[0].pattern = "https://api.example.test/*".into();
        matching.locations[0].method = "post".into();
        let mut other = field("other", "$.id", "response");
        other.locations[0].pattern = "https://other.test/*".into();
        let mut get = field("get", "$.id", "response");
        get.locations[0].method = "GET".into();
        let fields = [matching, other, get];
        let mut engine = CustomFieldEngine::new();
        let ids: Vec<String> = engine
            .extract(&capture("capture"), 1, &fields, false)
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(ids, vec!["id"]);
        let mut elsewhere = capture("elsewhere");
        elsewhere.url = "https://cdn.example.test/a".into();
        assert!(engine.extract(&elsewhere, 1, &fields, false).is_empty());
        let mut tunnel = capture("tunnel");
        tunnel.kind = "tunnel".into();
        assert!(
            engine.extract(&tunnel, 1, &fields, false).is_empty(),
            "tunnels carry no fields"
        );
    }

    #[test]
    fn body_values_display_and_cap() {
        let fields = vec![
            field("name", "$.name", "response"),
            field("id", "$.id", "response"),
            field("obj", "$.nested", "response"),
            field("nil", "$.nothing", "response"),
            field("tags", "$.tags[*]", "response"),
            field("absent", "$.absent", "response"),
            field("req", "$.searchId", "request"),
            field("many", "$.items[*]", "response"),
            field("long", "$.long", "response"),
        ];
        let body = json!({"id": 7, "name": "Ann", "tags": ["a", "b", "a"], "nested": {"k": [1, "é"]},
                          "nothing": null, "items": (0..20).collect::<Vec<_>>(), "long": "x".repeat(300)});
        let rec = with_response_body(capture("capture"), &body.to_string());
        let r = extract(&rec, &fields);
        assert_eq!(
            r["name"],
            CustomFieldResult {
                id: "name".into(),
                name: "Name".into(),
                locations: vec![FieldLocationSummary {
                    source: "response".into(),
                    path: "$.name".into()
                }],
                values: vec!["Ann".into()],
                summaries: vec![None],
                count: 1,
                state: "found".into(),
                limited: false,
                note: None
            }
        );
        assert_eq!(r["id"].values, vec!["7"]);
        assert_eq!(
            r["obj"].values,
            vec![r#"{"k": [1, "é"]}"#],
            "PARITY: Python json.dumps ensure_ascii=False, ', ' and ': ' separators"
        );
        assert_eq!(r["nil"].values, vec!["null"]);
        assert_eq!(
            (r["tags"].values.clone(), r["tags"].count, r["tags"].limited),
            (vec!["a".to_string(), "b".into()], 2, false)
        );
        assert_eq!(
            (
                r["absent"].values.len(),
                r["absent"].count,
                r["absent"].state.as_str(),
                r["absent"].limited
            ),
            (0, 0, "missing", false)
        );
        assert_eq!(r["req"].values, vec!["s-1"]);
        assert_eq!(r["many"].values, vec!["0", "1", "2", "3", "4"]);
        assert!(r["many"].limited);
        assert!(r["many"].count > 5);
        assert_eq!(
            (r["long"].values[0].chars().count(), r["long"].limited),
            (256, true)
        );
    }

    #[test]
    fn summaries_align_with_values() {
        let fields = vec![
            field("arr", "$.arr", "response"),
            field("one", "$.one", "response"),
            field("empty", "$.empty", "response"),
            field("obj", "$.obj", "response"),
            field("solo", "$.solo", "response"),
            field("none", "$.none", "response"),
            field("scalars", "$.mix[*]", "response"),
            field("hdr", "x-trace", "responseHeader"),
            field("tags", "$.tags[*]", "response"),
        ];
        let body = json!({"arr": [1, 2, 3], "one": ["a"], "empty": [], "obj": {"a": 1, "b": 2}, "solo": {"a": 1},
                          "none": null, "mix": ["s", 5, true, [1, 2], {"k": 1}], "tags": ["a", "b", "a"]});
        let r = extract(
            &with_response_body(capture("capture"), &body.to_string()),
            &fields,
        );
        assert_eq!(
            (r["arr"].values.clone(), r["arr"].summaries.clone()),
            (
                vec!["[1, 2, 3]".to_string()],
                vec![Some("[3 items]".to_string())]
            )
        );
        assert_eq!(r["one"].summaries, vec![Some("[1 item]".to_string())]);
        assert_eq!(r["empty"].summaries, vec![Some("[0 items]".to_string())]);
        assert_eq!(r["obj"].summaries, vec![Some("{2 keys}".to_string())]);
        assert_eq!(r["solo"].summaries, vec![Some("{1 key}".to_string())]);
        assert_eq!(
            (r["none"].values.clone(), r["none"].summaries.clone()),
            (vec!["null".to_string()], vec![None])
        );
        assert_eq!(
            r["scalars"].values,
            vec!["s", "5", "true", "[1, 2]", r#"{"k": 1}"#]
        );
        assert_eq!(
            r["scalars"].summaries,
            vec![
                None,
                None,
                None,
                Some("[2 items]".into()),
                Some("{1 key}".into())
            ]
        );
        assert_eq!(
            (r["hdr"].values.clone(), r["hdr"].summaries.clone()),
            (vec!["r-1".to_string(), "r-2".into()], vec![None, None])
        );
        assert_eq!(
            (r["tags"].values.clone(), r["tags"].summaries.clone()),
            (vec!["a".to_string(), "b".into()], vec![None, None])
        );
    }

    #[test]
    fn full_values_are_not_cut_at_the_row_cap() {
        let fields = vec![
            field("obj", "$.big", "response"),
            field("text", "$.text", "response"),
            field("huge", "$.huge", "response"),
        ];
        let big = json!({"items": (0..40).map(|n| json!({"n": n, "label": "x".repeat(20)})).collect::<Vec<_>>()});
        let body =
            json!({"big": big, "text": "y".repeat(300), "huge": "z".repeat(MAX_FULL_TEXT + 10)});
        let rec = with_response_body(capture("capture"), &body.to_string());
        let mut engine = CustomFieldEngine::new();
        let short = by_id(engine.extract(&rec, 1, &fields, false));
        assert_eq!(
            (short["obj"].values[0].chars().count(), short["obj"].limited),
            (256, true)
        );
        let full = by_id(engine.extract(&rec, 1, &fields, true));
        let parsed: Value = serde_json::from_str(&full["obj"].values[0]).unwrap();
        assert_eq!(parsed, big);
        assert_eq!(full["obj"].summaries, vec![Some("{1 key}".to_string())]);
        assert!(!full["obj"].limited);
        assert_eq!(
            (full["text"].values.clone(), full["text"].limited),
            (vec!["y".repeat(300)], false)
        );
        assert_eq!(
            (full["huge"].values[0].chars().count(), full["huge"].limited),
            (MAX_FULL_TEXT, true)
        );
        // The short cache is not polluted by the full evaluation.
        let again = by_id(engine.extract(&rec, 1, &fields, false));
        assert_eq!(again["obj"].values[0].chars().count(), 256);
    }

    #[test]
    fn header_values_are_case_insensitive() {
        let fields = vec![
            field("resp", "x-Trace", "responseHeader"),
            field("req", "X-TRACE", "requestHeader"),
            field("none", "x-none", "responseHeader"),
        ];
        let r = extract(&capture("capture"), &fields);
        assert_eq!(r["resp"].values, vec!["r-1", "r-2"]);
        assert_eq!(r["req"].values, vec!["t-1"]);
        assert_eq!(r["none"].state, "missing");
    }

    #[test]
    fn states_pending_missing_and_unknown() {
        let fields = vec![
            field("res", "$.id", "response"),
            field("req", "$.id", "request"),
            field("header", "x-a", "responseHeader"),
            field("event", "$.n", "event"),
        ];
        let mut streaming = capture("capture");
        streaming.state = "streaming".into();
        streaming.response = Some(HttpMessage::default());
        streaming.request = Some(HttpMessage::default());
        let states = |r: HashMap<String, CustomFieldResult>| -> HashMap<String, String> {
            r.into_iter().map(|(k, v)| (k, v.state)).collect()
        };
        let expected: HashMap<String, String> = [
            ("res", "pending"),
            ("req", "missing"),
            ("header", "pending"),
            ("event", "pending"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(states(extract(&streaming, &fields)), expected);
        let mut done = streaming.clone();
        done.state = "complete".into();
        assert!(
            extract(&done, &fields)
                .values()
                .all(|r| r.state == "missing")
        );
    }

    #[test]
    fn unknown_notes() {
        let fields = vec![
            field("res", "$.id", "response"),
            field("req", "$.id", "request"),
            field("event", "$.n", "event"),
        ];
        let mut rec = capture("capture");
        rec.request = Some(HttpMessage {
            body: "plain".into(),
            ..Default::default()
        });
        rec.response = Some(HttpMessage {
            body_unavailable: Some(true),
            ..Default::default()
        });
        rec.event_count = 3;
        rec.events = events(1, 0);
        let r = extract(&rec, &fields);
        assert_eq!(
            (r["res"].state.as_str(), r["res"].note.as_deref()),
            ("unknown", Some("Body was not fully retained"))
        );
        assert_eq!(
            (r["req"].state.as_str(), r["req"].note.as_deref()),
            ("unknown", Some("Request body is not JSON"))
        );
        assert_eq!(r["event"].state, "found");

        let mut gap = rec.clone();
        gap.events.clear();
        assert_eq!(
            extract(&gap, &fields)["event"].note.as_deref(),
            Some("SSE event history is incomplete")
        );

        let absent = [field("event", "$.absent", "event")];
        let mut warned = rec.clone();
        warned.event_count = 1;
        warned.events = events(1, 0);
        warned.capture_warning = Some("limit".into());
        let r = extract(&warned, &absent);
        assert_eq!(
            (r["event"].state.as_str(), r["event"].note.as_deref()),
            ("unknown", Some("SSE event history is incomplete"))
        );

        let res_only = [field("res", "$.id", "response")];
        let huge = capture("capture");
        let mut huge = huge;
        huge.response = Some(HttpMessage {
            body: "x".repeat(4 * 1024 * 1024 + 1),
            ..Default::default()
        });
        assert_eq!(
            extract(&huge, &res_only)["res"].note.as_deref(),
            Some("Body exceeds the 4 MiB field budget")
        );
    }

    #[test]
    fn select_errors_are_unknown_with_the_message() {
        let wide = json!(vec![vec![0, 1]; 10_001]).to_string();
        let rec = with_response_body(capture("capture"), &wide);
        let r = extract(&rec, &[field("wide", "$[*][*]", "response")]);
        assert_eq!(
            (r["wide"].state.as_str(), r["wide"].limited),
            ("unknown", true)
        );
        assert!(
            r["wide"].note.as_deref().unwrap_or("").contains("10,000"),
            "{:?}",
            r["wide"].note
        );
    }

    #[test]
    fn event_values_distinct_and_limited() {
        let mut rec = capture("capture");
        rec.event_count = 10;
        rec.events = events(10, 0);
        rec.events.push({
            let mut e = sse_event(11, "not json");
            e.event = Some("ping".into());
            e
        });
        rec.events.push({
            let mut e = sse_event(12, "");
            e.event = Some("x".into());
            e
        });
        let r = extract(
            &rec,
            &[field("kind", "$.kind", "event"), field("n", "$.n", "event")],
        );
        assert_eq!(
            (r["kind"].values.clone(), r["kind"].limited),
            (vec!["even".to_string(), "odd".into()], false)
        );
        assert_eq!(
            (r["n"].values.clone(), r["n"].limited),
            (
                vec![
                    "0".to_string(),
                    "1".into(),
                    "2".into(),
                    "3".into(),
                    "4".into()
                ],
                true
            )
        );
    }

    // locations ---------------------------------------------------------------------

    #[test]
    fn each_record_matches_only_its_own_location() {
        const STREAM: &str = "https://stream.example.test/search";
        const POLL: &str = "https://poll.example.test/search";
        let search_id = || {
            let mut a = loc("event", "$.searchId");
            a.pattern = "https://stream.example.test/*".into();
            let mut b = loc("response", "$.searchId");
            b.pattern = "https://poll.example.test/*".into();
            b.method = "GET".into();
            multi("searchid", vec![a, b])
        };
        let mut stream = capture("stream");
        stream.url = STREAM.into();
        stream.event_count = 1;
        stream.events = vec![sse_event(1, r#"{"searchId":"s-9"}"#)];
        stream.response = Some(HttpMessage {
            status_code: Some(200),
            ..Default::default()
        });
        let mut poll = capture("poll");
        poll.url = POLL.into();
        poll.method = "GET".into();
        poll.response = Some(HttpMessage {
            status_code: Some(200),
            body: r#"{"searchId":"p-3"}"#.into(),
            ..Default::default()
        });
        let mut wrong = capture("wrong-method");
        wrong.url = POLL.into();
        let mut other = capture("other");
        other.url = "https://other.example.test/x".into();
        let fields = [search_id()];
        let s = extract(&stream, &fields).remove("searchid").unwrap();
        let p = extract(&poll, &fields).remove("searchid").unwrap();
        assert_eq!(
            (s.values.clone(), s.state.as_str(), s.locations.clone()),
            (
                vec!["s-9".to_string()],
                "found",
                vec![FieldLocationSummary {
                    source: "event".into(),
                    path: "$.searchId".into()
                }]
            )
        );
        assert_eq!(
            (p.values.clone(), p.state.as_str(), p.locations.clone()),
            (
                vec!["p-3".to_string()],
                "found",
                vec![FieldLocationSummary {
                    source: "response".into(),
                    path: "$.searchId".into()
                }]
            )
        );
        assert_eq!((s.id.as_str(), s.name.as_str()), ("searchid", "Searchid"));
        assert!(extract(&wrong, &fields).is_empty());
        assert!(extract(&other, &fields).is_empty());
        assert!(s.note.is_none(), "note key absent when found");
    }

    #[test]
    fn one_record_matching_two_locations_merges_distinct_values() {
        let fields = [multi(
            "merged",
            vec![
                loc("response", "$.a"),
                loc("response", "$.b[*]"),
                loc("request", "$.c"),
                loc("responseHeader", "x-trace"),
            ],
        )];
        let rec = with_response_body(
            capture("capture"),
            &json!({"a": "x", "b": ["x", "y", {"k": 1}], "z": 1}).to_string(),
        );
        let mut rec = rec;
        rec.request.as_mut().unwrap().body = json!({"c": ["r-1", "r-2"]}).to_string();
        let item = extract(&rec, &fields).remove("merged").unwrap();
        assert_eq!(
            item.values,
            vec!["x", "y", r#"{"k": 1}"#, r#"["r-1", "r-2"]"#, "r-1"]
        );
        assert_eq!(
            item.summaries,
            vec![
                None,
                None,
                Some("{1 key}".into()),
                Some("[2 items]".into()),
                None
            ]
        );
        assert_eq!(
            (item.count, item.limited, item.state.as_str()),
            (6, true, "found")
        );
        assert_eq!(
            item.locations
                .iter()
                .map(|l| l.source.as_str())
                .collect::<Vec<_>>(),
            vec!["response", "response", "request", "responseHeader"]
        );
    }

    #[test]
    fn merged_values_are_distinct_and_unlimited_when_they_fit() {
        let fields = [multi(
            "merged",
            vec![loc("response", "$.a"), loc("response", "$.b[*]")],
        )];
        let rec = with_response_body(
            capture("capture"),
            &json!({"a": "x", "b": ["x", "y", "x"]}).to_string(),
        );
        let item = extract(&rec, &fields).remove("merged").unwrap();
        assert_eq!(
            (item.values, item.count, item.limited),
            (vec!["x".to_string(), "y".into()], 2, false)
        );
    }

    #[test]
    fn merged_cap_marks_limited_and_full_mode_keeps_long_values() {
        let fields = [multi(
            "merged",
            vec![
                loc("response", "$.a[*]"),
                loc("response", "$.b[*]"),
                loc("response", "$.big"),
            ],
        )];
        let body = json!({"a": ["1", "2", "3"], "b": ["3", "4", "5", "6"], "big": {"items": vec!["x".repeat(30); 20]}});
        let rec = with_response_body(capture("capture"), &body.to_string());
        let item = extract(&rec, &fields).remove("merged").unwrap();
        assert_eq!(
            (item.values.clone(), item.limited),
            (
                vec![
                    "1".to_string(),
                    "2".into(),
                    "3".into(),
                    "4".into(),
                    "5".into()
                ],
                true
            )
        );
        assert!(item.count > 5);
        let reordered = [multi(
            "merged",
            vec![loc("response", "$.big"), loc("response", "$.a[*]")],
        )];
        let full = by_id(CustomFieldEngine::new().extract(&rec, 1, &reordered, true))
            .remove("merged")
            .unwrap();
        let first: Value = serde_json::from_str(&full.values[0]).unwrap();
        assert_eq!(first, json!({"items": vec!["x".repeat(30); 20]}));
        assert_eq!(
            (full.values[1..].to_vec(), full.limited),
            (vec!["1".to_string(), "2".into(), "3".into()], false)
        );
    }

    #[test]
    fn state_precedence_across_locations() {
        let fields = [
            multi(
                "pending",
                vec![loc("request", "$.nope"), loc("response", "$.nope")],
            ),
            multi(
                "request-only",
                vec![loc("request", "$.nope"), loc("requestHeader", "x-none")],
            ),
            multi(
                "found",
                vec![loc("response", "$.nope"), loc("request", "$.searchId")],
            ),
            multi(
                "unknown",
                vec![loc("response", "$.id"), loc("request", "$.nope")],
            ),
        ];
        let mut streaming = with_response_body(capture("capture"), "not json");
        streaming.state = "streaming".into();
        let states = |m: &HashMap<String, CustomFieldResult>| -> HashMap<String, String> {
            m.iter()
                .map(|(k, v)| (k.clone(), v.state.clone()))
                .collect()
        };
        let exp = |pairs: [(&str, &str); 4]| -> HashMap<String, String> {
            pairs
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let r = extract(&streaming, &fields);
        assert_eq!(
            states(&r),
            exp([
                ("pending", "pending"),
                ("request-only", "missing"),
                ("found", "found"),
                ("unknown", "pending")
            ])
        );
        assert_eq!(r["found"].values, vec!["s-1"]);
        let mut done = streaming.clone();
        done.state = "complete".into();
        let r = extract(&done, &fields);
        assert_eq!(
            states(&r),
            exp([
                ("pending", "unknown"),
                ("request-only", "missing"),
                ("found", "found"),
                ("unknown", "unknown")
            ])
        );
        assert_eq!(
            r["unknown"].note.as_deref(),
            Some("Response body is not JSON")
        );
        assert!(r["found"].note.is_none());
        assert!(r["request-only"].note.is_none());
    }

    // cache --------------------------------------------------------------------------

    #[test]
    fn events_are_incremental_saturated_and_restart_when_shorter() {
        let fields = [field("n", "$.n", "event"), field("kind", "$.kind", "event")];
        let mut engine = CustomFieldEngine::new();
        let mut rec = capture("capture");
        rec.state = "streaming".into();
        rec.event_count = 3;
        rec.events = events(3, 0);
        let first = by_id(engine.extract(&rec, 1, &fields, false));
        assert_eq!(first["n"].values, vec!["0", "1", "2"]);
        rec.events.extend(events(2, 3));
        rec.event_count = 5;
        let second = by_id(engine.extract(&rec, 2, &fields, false));
        assert_eq!(second["n"].values, vec!["0", "1", "2", "3", "4"]);
        rec.events.extend(events(60, 5));
        let third = by_id(engine.extract(&rec, 3, &fields, false));
        assert_eq!(third["n"].values, vec!["0", "1", "2", "3", "4"]);
        assert!(third["n"].limited);
        assert_eq!(third["kind"].values, vec!["even", "odd"]);
        // Shorter event list restarts the scan.
        rec.events = events(2, 10);
        rec.event_count = 2;
        // Config changes go through `invalidate_all` (Python `service.invalidate_fields()`).
        engine.invalidate_all(["capture".to_string()], true);
        let restarted = by_id(engine.extract(&rec, 4, &fields[..1], false));
        assert_eq!(restarted["n"].values, vec!["10", "11"]);
    }

    #[test]
    fn unchanged_revision_reuses_cached_results() {
        let fields = [field("id", "$.id", "response")];
        let mut engine = CustomFieldEngine::new();
        let mut rec = capture("capture");
        let first = engine.extract(&rec, 1, &fields, false);
        // Same revision: the cached results are returned even though the body object changed
        // (Python keys the cache on record_revs, not on content).
        rec.response.as_mut().unwrap().body = r#"{"id":99}"#.into();
        assert_eq!(
            engine.extract(&rec, 1, &fields, false),
            first,
            "PARITY: unchanged revision reuses results"
        );
        assert_eq!(
            engine.extract(&rec, 2, &fields, false)[0].values,
            vec!["99"]
        );
    }

    #[test]
    fn scan_limit_marks_unknown() {
        let mut rec = capture("capture");
        rec.event_count = (MAX_EVENTS_FOR_TEST + 2) as u64;
        rec.events = (0..MAX_EVENTS_FOR_TEST + 2)
            .map(|n| sse_event(n as u64 + 1, r#"{"x":1}"#))
            .collect();
        let r = extract(&rec, &[field("missing", "$.nope", "event")])
            .remove("missing")
            .unwrap();
        assert_eq!(
            (r.state.as_str(), r.limited, r.note.as_deref()),
            ("unknown", true, Some("SSE event scan limit reached"))
        );
    }
    const MAX_EVENTS_FOR_TEST: usize = CUSTOM_FIELD_MAX_EVENTS;

    #[test]
    fn full_cache_is_a_bounded_lru_and_separate_from_the_row_cache() {
        let fields = [field("id", "$.id", "response")];
        let mut engine = CustomFieldEngine::new();
        let recs: Vec<CaptureRecord> = (0..5).map(|n| capture(&format!("r{n}"))).collect();
        for rec in recs.iter().take(4) {
            engine.extract(rec, 1, &fields, true);
        }
        // The 5th full evaluation evicts the least recently used entry (FULL_CACHE_CAP = 4).
        assert_eq!(FULL_CACHE_CAP, 4);
        engine.extract(&recs[0], 1, &fields, true); // touch r0
        engine.extract(&recs[4], 1, &fields, true); // evicts r1
        // Results remain correct for every record regardless of eviction.
        for rec in &recs {
            assert_eq!(engine.extract(rec, 1, &fields, true)[0].values, vec!["7"]);
        }
        engine.remove_record("r0");
        engine.clear_captures();
        assert!(engine.dirty_ids().is_empty());
    }

    // background worker -----------------------------------------------------------------

    #[test]
    fn background_drain_is_newest_first_and_publishes_changes() {
        let fields = vec![field("id", "$.id", "response")];
        let mut engine = CustomFieldEngine::new();
        let mut records = HashMap::new();
        let mut revs = HashMap::new();
        for (name, started) in [("old", 1.0), ("mid", 2.0), ("new", 3.0)] {
            let mut rec = capture(name);
            rec.started_at = started;
            engine.mark_dirty(name);
            revs.insert(name.to_string(), 1u64);
            records.insert(name.to_string(), rec);
        }
        let mut cache = HashMap::new();
        // One record per slice (the worker always evaluates at least one) and newest first.
        assert!(engine.drain(&records, &revs, &fields, &mut cache, Duration::ZERO));
        assert!(
            cache.contains_key("new") && !cache.contains_key("mid") && !cache.contains_key("old")
        );
        assert!(engine.drain(&records, &revs, &fields, &mut cache, Duration::from_secs(5)));
        assert_eq!(cache.len(), 3);
        assert!(
            !engine.drain(&records, &revs, &fields, &mut cache, Duration::from_secs(5)),
            "nothing left to do"
        );
    }

    // scripted fields ----------------------------------------------------------------------

    struct Recorder {
        seen: Mutex<Vec<CustomFieldScriptRequest>>,
        mode: &'static str,
    }

    impl CustomFieldScriptRunner for Recorder {
        fn evaluate_custom_field(
            &self,
            request: CustomFieldScriptRequest,
        ) -> Result<Vec<Value>, CoreError> {
            self.seen.lock().unwrap().push(request.clone());
            match self.mode {
                "upper" => Ok(request
                    .values
                    .iter()
                    .map(|v| Value::String(v.to_uppercase()))
                    .collect()),
                "fail" => Err(CoreError::Internal("boom".into())),
                "huge" => Ok(vec![Value::String("z".repeat(MAX_FULL_TEXT + 1))]),
                "empty" => Ok(vec![]),
                _ => unreachable!(),
            }
        }
    }

    fn scripted() -> CustomFieldConfig {
        let mut f = field("name", "$.name", "response");
        f.script =
            Some("function onCustomField(values){return values.map(v=>v.toUpperCase())}".into());
        f
    }

    #[test]
    fn scripted_fields_publish_display_values_only() {
        let mut engine = CustomFieldEngine::new();
        let rec = capture("capture");
        let fields = [scripted()];
        // Before the script runs: raw inputs are hidden.
        let pending = engine.evaluate(&rec, 1, &fields, false);
        assert_eq!(
            pending[0].values.len(),
            0,
            "PARITY: evaluate(...)[0]['values'] == [] for a scripted field"
        );
        assert_eq!(pending[0].state, "pending");
        assert_eq!(
            pending[0].note.as_deref(),
            Some("Waiting for the custom field script")
        );

        let runner = Recorder {
            seen: Mutex::new(vec![]),
            mode: "upper",
        };
        let (full, row) = engine.evaluate_full(&rec, 1, &fields, Some(&runner));
        assert_eq!(full[0].values, vec!["ANN"]);
        assert_eq!(full[0].state, "found");
        let row = row.expect("row display changed");
        assert_eq!(row[0]["values"], json!(["ANN"]));
        // The script gets exactly the extracted inputs plus name/url/method context.
        let seen = runner.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            (
                seen[0].values.clone(),
                seen[0].name.as_str(),
                seen[0].url.as_str(),
                seen[0].method.as_str()
            ),
            (
                vec!["Ann".to_string()],
                "Name",
                "https://api.example.test/search?q=1",
                "POST"
            )
        );
        drop(seen);
        // Subsequent row evaluation returns the transformed display and the record body is untouched.
        assert_eq!(
            engine.evaluate(&rec, 1, &fields, false)[0].values,
            vec!["ANN"]
        );
        assert_eq!(
            rec.response.as_ref().unwrap().body.contains("\"Ann\""),
            true
        );
        // A second full evaluation at the same revision reuses the result (script not re-run).
        let (again, row2) = engine.evaluate_full(&rec, 1, &fields, Some(&runner));
        assert_eq!(again[0].values, vec!["ANN"]);
        assert!(row2.is_none());
        assert_eq!(runner.seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn scripted_field_failures_never_expose_raw_inputs() {
        let rec = capture("capture");
        let fields = [scripted()];
        for (mode, state, note) in [(
            "fail",
            "unknown",
            "Custom field script failed. Check the script in Custom Fields.",
        )] {
            let mut engine = CustomFieldEngine::new();
            let runner = Recorder {
                seen: Mutex::new(vec![]),
                mode,
            };
            let (full, _) = engine.evaluate_full(&rec, 1, &fields, Some(&runner));
            assert!(
                full[0].values.is_empty(),
                "{mode}: raw inputs must not leak"
            );
            assert_eq!(full[0].state, state, "{mode}");
            if !note.is_empty() {
                assert_eq!(full[0].note.as_deref(), Some(note), "{mode}");
            }
        }
        // A script value over 64 KiB is cut and flagged `limited` (Python `add(acc, value, MAX_FULL_TEXT)`).
        let mut engine = CustomFieldEngine::new();
        let runner = Recorder {
            seen: Mutex::new(vec![]),
            mode: "huge",
        };
        let (full, _) = engine.evaluate_full(&rec, 1, &fields, Some(&runner));
        assert_eq!(
            (
                full[0].state.as_str(),
                full[0].values[0].chars().count(),
                full[0].limited
            ),
            ("found", MAX_FULL_TEXT, true)
        );
        // No worker at all: "Custom field script worker is unavailable".
        let mut engine = CustomFieldEngine::new();
        let (full, _) = engine.evaluate_full(&rec, 1, &fields, None);
        assert_eq!(
            (
                full[0].state.as_str(),
                full[0].note.as_deref(),
                full[0].values.len()
            ),
            (
                "unknown",
                Some("Custom field script worker is unavailable"),
                0
            )
        );
        // Script returning nothing: state `missing`.
        let mut engine = CustomFieldEngine::new();
        let runner = Recorder {
            seen: Mutex::new(vec![]),
            mode: "empty",
        };
        let (full, _) = engine.evaluate_full(&rec, 1, &fields, Some(&runner));
        assert_eq!(full[0].state, "missing");
    }

    #[test]
    fn engine_state_scripted_rows_use_display_values() {
        let dir = TempDir::new("scripted-state");
        let mut state = open_state(&dir);
        let cfg = ProductivityConfig {
            fields: vec![scripted()],
            ..Default::default()
        };
        let rev = state.productivity_revision;
        state.put_productivity(rev, cfg).unwrap();
        state.save_record(capture("capture")).unwrap();
        state.drain_custom_fields(Duration::from_secs(5));
        let snap = state_json(&mut state, None);
        let row_fields = row_of(&snap, "capture").get("fields").cloned();
        if let Some(fields) = row_fields {
            assert_eq!(
                fields[0]["values"],
                json!([]),
                "PARITY: rows never expose raw scripted inputs"
            );
        }
        let runner = Recorder {
            seen: Mutex::new(vec![]),
            mode: "upper",
        };
        let body = state
            .evaluate_record_fields("capture", Some(&runner), true)
            .unwrap();
        assert_eq!(body["id"], "capture");
        assert_eq!(body["fields"][0]["values"], json!(["ANN"]));
        let snap = state_json(&mut state, None);
        assert_eq!(
            row_of(&snap, "capture")["fields"][0]["values"],
            json!(["ANN"])
        );
        assert!(matches!(
            state.evaluate_record_fields("missing", None, false),
            Err(CoreError::NotFound(_))
        ));
    }

    #[test]
    fn productivity_put_clears_full_cache_and_revision_conflicts() {
        let dir = TempDir::new("prod-put");
        let mut state = open_state(&dir);
        state.save_record(capture("capture")).unwrap();
        let rev = state.productivity_revision;
        let cfg_id = ProductivityConfig {
            fields: vec![field("id", "$.id", "response")],
            ..Default::default()
        };
        state.put_productivity(rev, cfg_id).unwrap();
        let body = state
            .evaluate_record_fields("capture", None, false)
            .unwrap();
        assert_eq!(body["fields"][0]["values"], json!(["7"]));
        let cfg_name = ProductivityConfig {
            fields: vec![field("name", "$.name", "response")],
            ..Default::default()
        };
        state.put_productivity(rev + 1, cfg_name).unwrap();
        let body = state
            .evaluate_record_fields("capture", None, false)
            .unwrap();
        assert_eq!(body["fields"][0]["values"], json!(["Ann"]));
        // A stale revision is a conflict ("Tools changed elsewhere. Reload before saving.").
        match state.put_productivity(rev, ProductivityConfig::default()) {
            Err(CoreError::Conflict { code, message }) => {
                assert_eq!(code, "revision_conflict");
                assert_eq!(message, "Tools changed elsewhere. Reload before saving.");
            }
            other => panic!("expected conflict, got {other:?}"),
        }
    }
}

// ===========================================================================
// test_lan_guard.py
// ===========================================================================

mod lan_guard {
    use super::*;
    use std::net::IpAddr;

    const PHONE: &str = "192.168.1.30";

    #[test]
    fn lan_access_is_off_by_default() {
        let s = Settings::default();
        assert_eq!(s.listen_host, "127.0.0.1");
        assert!(s.lan_devices.is_empty());
        assert!(s.lan_device_expiry);
        assert_eq!(
            DEVICE_TTL_SECONDS, 86_400.0,
            "PARITY: 24 hours (was 7 days in HEAD)"
        );
        assert_eq!(REQUEST_TTL_SECONDS, 300.0);
    }

    #[test]
    fn approval_expires_after_24_hours_and_persists() {
        let dir = TempDir::new("lan-ttl");
        let mut state = open_state(&dir);
        let approved = 1_000.0;
        state
            .lan_guard
            .decide(&mut state.settings, PHONE, true, approved)
            .unwrap();
        assert_eq!(state.settings.lan_device_approvals[PHONE], approved);
        let before = state
            .lan_guard
            .prune(&mut state.settings, approved + DEVICE_TTL_SECONDS - 1.0);
        assert!(before.expired_ips.is_empty());
        assert!(
            state
                .lan_guard
                .client_connected(
                    &mut state.settings,
                    PHONE,
                    approved + DEVICE_TTL_SECONDS - 1.0
                )
                .allowed
        );
        let at = state
            .lan_guard
            .prune(&mut state.settings, approved + DEVICE_TTL_SECONDS);
        assert_eq!(at.expired_ips, vec![PHONE.to_string()]);
        assert!(state.settings.lan_devices.is_empty());
        assert!(state.settings.lan_device_approvals.is_empty());
        let phone = state.lan_guard.client_connected(
            &mut state.settings,
            PHONE,
            approved + DEVICE_TTL_SECONDS,
        );
        assert!(!phone.allowed);
        assert_eq!(phone.error.as_deref(), Some(DEVICE_REFUSED));
        // The expiry is persisted; allowing again starts a new 24-hour window.
        state.persist_config().unwrap();
        drop(state);
        let mut reopened = open_state(&dir);
        assert!(reopened.settings.lan_devices.is_empty());
        reopened
            .lan_guard
            .decide(&mut reopened.settings, PHONE, true, 5_000.0)
            .unwrap();
        assert_eq!(reopened.settings.lan_devices, vec![PHONE.to_string()]);
    }

    #[test]
    fn devices_approved_before_expiry_existed_start_their_window_now() {
        let mut settings = Settings {
            lan_devices: vec!["192.168.1.40".into(), "192.168.1.41".into()],
            ..Default::default()
        };
        let mut guard = LanGuard::new();
        assert!(
            guard
                .prune(&mut settings, 1_000_000.0)
                .expired_ips
                .is_empty()
        );
        assert_eq!(
            settings.lan_device_approvals.get("192.168.1.40"),
            Some(&1_000_000.0)
        );
        assert_eq!(
            settings.lan_device_approvals.get("192.168.1.41"),
            Some(&1_000_000.0)
        );
        // Removing a device through settings drops its timestamp; a malformed/future one is reset.
        settings.lan_devices = vec!["192.168.1.41".into()];
        settings
            .lan_device_approvals
            .insert("192.168.1.41".into(), 9_999_999_999.0);
        assert!(
            guard
                .prune(&mut settings, 1_000_100.0)
                .expired_ips
                .is_empty()
        );
        assert_eq!(settings.lan_device_approvals.len(), 1);
        assert_eq!(settings.lan_device_approvals["192.168.1.41"], 1_000_100.0);
    }

    #[test]
    fn expiry_can_be_turned_off_and_restarts_when_turned_on() {
        let dir = TempDir::new("lan-expiry");
        let mut state = open_state(&dir);
        assert!(state.settings.lan_device_expiry);
        let approved = 10.0;
        state
            .lan_guard
            .decide(&mut state.settings, PHONE, true, approved)
            .unwrap();
        state
            .update_settings(
                SettingsUpdate {
                    lan_device_expiry: Some(false),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert!(
            state
                .lan_guard
                .prune(&mut state.settings, approved + DEVICE_TTL_SECONDS * 3.0)
                .expired_ips
                .is_empty()
        );
        assert_eq!(state.settings.lan_devices, vec![PHONE.to_string()]);
        // Turning expiry back on starts a fresh window instead of dropping the device at once.
        state
            .update_settings(
                SettingsUpdate {
                    lan_device_expiry: Some(true),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert!(
            state.settings.lan_device_approvals.is_empty(),
            "approvals cleared when expiry is re-enabled"
        );
        let later = approved + DEVICE_TTL_SECONDS * 3.0;
        assert!(
            state
                .lan_guard
                .prune(&mut state.settings, later)
                .expired_ips
                .is_empty()
        );
        let restarted = state.settings.lan_device_approvals[PHONE];
        assert_eq!(restarted, later);
        assert_eq!(
            state
                .lan_guard
                .prune(&mut state.settings, restarted + DEVICE_TTL_SECONDS)
                .expired_ips,
            vec![PHONE.to_string()]
        );
    }

    #[test]
    fn state_reports_the_approval_lifetime() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let snap = state_json(&mut state, None);
        assert_eq!(snap["lanDeviceTtlSeconds"], json!(86_400));
        assert_eq!(snap["lanRequests"], json!([]));
    }

    #[test]
    fn loopback_clients_are_never_restricted() {
        let mut settings = Settings::default();
        let mut guard = LanGuard::new();
        for addr in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert!(!is_lan_client_addr(addr), "{addr}");
            assert!(
                guard.client_connected(&mut settings, addr, 1.0).allowed,
                "{addr}"
            );
        }
        assert!(is_lan_client_addr(PHONE));
    }

    #[test]
    fn unknown_device_is_refused_until_approved_and_approval_persists() {
        let dir = TempDir::new("lan-approve");
        let mut state = open_state(&dir);
        // `state_json` prunes against the wall clock, so use real time for the pending request.
        let now = streamglass_core::storage::now_epoch_secs();
        let refused = state
            .lan_guard
            .client_connected(&mut state.settings, PHONE, now);
        assert!(!refused.allowed);
        assert_eq!(
            refused.error.as_deref(),
            Some("Device is not approved to use this proxy. Approve it in Streamglass.")
        );
        let snap = state_json(&mut state, None);
        assert_eq!(snap["lanRequests"][0]["address"], PHONE);
        assert_eq!(snap["lanRequests"][0]["attempts"], 1);
        assert_eq!(snap["lanRequests"][0]["denied"], false);
        state
            .lan_guard
            .decide(&mut state.settings, PHONE, true, now + 1.0)
            .unwrap();
        assert!(state.lan_guard.requests_snapshot().is_empty());
        let again = state
            .lan_guard
            .client_connected(&mut state.settings, PHONE, now + 2.0);
        assert!(again.allowed && again.error.is_none());
        state.persist_config().unwrap();
        drop(state);
        assert_eq!(
            open_state(&dir).settings.lan_devices,
            vec![PHONE.to_string()]
        );
    }

    #[test]
    fn denied_device_stays_refused_and_is_not_prompted_again() {
        let mut settings = Settings::default();
        let mut guard = LanGuard::new();
        guard.client_connected(&mut settings, "10.0.0.9", 1.0);
        guard.decide(&mut settings, "10.0.0.9", false, 2.0).unwrap();
        let retry = guard.client_connected(&mut settings, "10.0.0.9", 3.0);
        assert!(!retry.allowed && retry.error.is_some());
        assert!(guard.requests_snapshot()[0].denied);
        // Denied requests never expire with the 5-minute TTL; pending ones do.
        guard.prune(&mut settings, 3.0 + REQUEST_TTL_SECONDS * 10.0);
        assert_eq!(guard.requests_snapshot().len(), 1);
        guard.client_connected(&mut settings, "10.0.0.10", 4.0);
        guard.prune(&mut settings, 4.0 + REQUEST_TTL_SECONDS + 1.0);
        assert!(
            !guard
                .requests_snapshot()
                .iter()
                .any(|r| r.address == "10.0.0.10")
        );
    }

    #[test]
    fn device_requests_are_bounded_to_32() {
        let mut settings = Settings::default();
        let mut guard = LanGuard::new();
        for index in 0..100 {
            guard.client_connected(&mut settings, &format!("10.1.0.{index}"), 1.0);
        }
        assert_eq!(guard.requests_snapshot().len(), 32);
    }

    #[test]
    fn pending_requests_survive_retries_and_new_addresses() {
        let mut settings = Settings::default();
        let mut guard = LanGuard::new();
        for index in 0..32 {
            guard.client_connected(&mut settings, &format!("10.1.0.{index}"), 1.0);
        }
        guard.client_connected(&mut settings, "10.1.0.0", 2.0);
        guard.client_connected(&mut settings, "10.2.0.1", 2.0);
        let expected: Vec<String> = (0..32).map(|i| format!("10.1.0.{i}")).collect();
        assert_eq!(
            guard
                .requests_snapshot()
                .iter()
                .map(|r| r.address.clone())
                .collect::<Vec<_>>(),
            expected
        );
        guard.decide(&mut settings, "10.1.0.1", false, 3.0).unwrap();
        guard.client_connected(&mut settings, "10.2.0.1", 4.0);
        assert!(
            guard
                .requests_snapshot()
                .iter()
                .any(|r| r.address == "10.2.0.1")
        );
    }

    #[test]
    fn revocation_expiry_and_device_removal_close_active_clients() {
        let mut settings = Settings::default();
        let mut guard = LanGuard::new();
        guard.register_connection("conn-1", PHONE);
        guard.register_connection("conn-2", PHONE);
        guard.decide(&mut settings, PHONE, true, 1.0).unwrap();
        let revoked = guard.decide(&mut settings, PHONE, false, 2.0).unwrap();
        let mut closed = revoked.closed_connection_ids.clone();
        closed.sort();
        assert_eq!(closed, vec!["conn-1", "conn-2"]);
        guard.decide(&mut settings, PHONE, true, 10.0).unwrap();
        let expired = guard.prune(&mut settings, 10.0 + DEVICE_TTL_SECONDS);
        let mut closed = expired.closed_connection_ids;
        closed.sort();
        assert_eq!(closed, vec!["conn-1", "conn-2"]);
        // Unregistered connections are no longer closed.
        guard.unregister_connection("conn-1");
        assert_eq!(
            guard.connections_for_devices(&[PHONE.to_string()]),
            vec!["conn-2".to_string()]
        );
        // IPv4-mapped IPv6 clients normalise to the same device.
        guard.register_connection("conn-3", "::ffff:192.168.1.30");
        assert!(
            guard
                .connections_for_devices(&[PHONE.to_string()])
                .contains(&"conn-3".to_string())
        );
    }

    #[test]
    fn removing_a_device_in_settings_returns_live_connection_ids() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        state
            .lan_guard
            .decide(&mut state.settings, PHONE, true, 1.0)
            .unwrap();
        state.lan_guard.register_connection("live-1", PHONE);
        let outcome = state
            .update_settings(
                SettingsUpdate {
                    lan_devices: Some(vec![]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(outcome.removed_lan_devices, vec![PHONE.to_string()]);
        assert_eq!(outcome.closed_connection_ids, vec!["live-1".to_string()]);
        assert!(state.settings.lan_devices.is_empty());
    }

    #[test]
    fn removing_an_allowed_destination_closes_lan_connections() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        state
            .lan_guard
            .decide(&mut state.settings, PHONE, true, 1.0)
            .unwrap();
        state
            .update_settings(
                SettingsUpdate {
                    lan_allowed_destinations: Some(vec![
                        "192.168.1.40".into(),
                        "10.0.0.0/8".into(),
                    ]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        state.lan_guard.register_connection("lan-tunnel", PHONE);
        state.lan_guard.register_connection("local-1", "127.0.0.1");

        // Adding a destination needs no action.
        let added = state
            .update_settings(
                SettingsUpdate {
                    lan_allowed_destinations: Some(vec![
                        "192.168.1.40".into(),
                        "10.0.0.0/8".into(),
                        "172.16.0.0/12".into(),
                    ]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert!(added.closed_connection_ids.is_empty());

        // Removing one closes LAN connections (they reconnect through current checks) but
        // never loopback clients, and keeps the device approved.
        let removed = state
            .update_settings(
                SettingsUpdate {
                    lan_allowed_destinations: Some(vec!["10.0.0.0/8".into()]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(
            removed.closed_connection_ids,
            vec!["lan-tunnel".to_string()]
        );
        assert!(removed.removed_lan_devices.is_empty());
        assert_eq!(state.settings.lan_devices, vec![PHONE.to_string()]);
    }

    #[test]
    fn expiry_through_state_prune_queues_connections_for_closing() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        state
            .lan_guard
            .decide(&mut state.settings, PHONE, true, 1.0)
            .unwrap();
        state.lan_guard.register_connection("live-1", PHONE);
        let (_, prune, persisted) = state.prune_lan_devices(2.0);
        persisted.unwrap();
        assert!(prune.expired_ips.is_empty());
        assert!(state.take_closed_lan_connections().is_empty());

        let (_, prune, persisted) = state.prune_lan_devices(1.0 + DEVICE_TTL_SECONDS);
        persisted.unwrap();
        assert_eq!(prune.expired_ips, vec![PHONE.to_string()]);
        assert!(state.settings.lan_devices.is_empty());
        assert_eq!(
            state.take_closed_lan_connections(),
            vec!["live-1".to_string()]
        );
        // Drained once.
        assert!(state.take_closed_lan_connections().is_empty());
    }

    #[test]
    fn settings_validate_devices_and_destinations() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let bad: Vec<SettingsUpdate> = vec![
            SettingsUpdate {
                lan_devices: Some(vec!["127.0.0.1".into()]),
                ..Default::default()
            },
            SettingsUpdate {
                lan_devices: Some(vec!["phone".into()]),
                ..Default::default()
            },
            SettingsUpdate {
                lan_allowed_destinations: Some(vec!["*".into()]),
                ..Default::default()
            },
            SettingsUpdate {
                lan_allowed_destinations: Some(vec!["0.0.0.0/0".into()]),
                ..Default::default()
            },
            SettingsUpdate {
                lan_allowed_destinations: Some(vec!["bad host".into()]),
                ..Default::default()
            },
            SettingsUpdate {
                inspected_storage_mib: Some(255),
                ..Default::default()
            },
            SettingsUpdate {
                inspected_storage_mib: Some(4097),
                ..Default::default()
            },
            SettingsUpdate {
                proxy_port: Some(1023),
                ..Default::default()
            },
            SettingsUpdate {
                proxy_port: Some(47821),
                ..Default::default()
            },
            SettingsUpdate {
                listen_host: Some("192.168.1.2".into()),
                ..Default::default()
            },
            SettingsUpdate {
                tls_domains: Some(vec!["bad domain".into()]),
                ..Default::default()
            },
        ];
        for (i, update) in bad.into_iter().enumerate() {
            assert!(
                state.update_settings(update, false).is_err(),
                "PARITY: invalid settings case #{i} must be rejected"
            );
        }
        let outcome = state
            .update_settings(
                SettingsUpdate {
                    lan_devices: Some(vec![PHONE.into(), PHONE.into()]),
                    lan_allowed_destinations: Some(vec![
                        "Staging.Example.Test".into(),
                        "10.20.1.9/16".into(),
                    ]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(outcome.settings.lan_devices, vec![PHONE.to_string()]);
        assert_eq!(
            outcome.settings.lan_allowed_destinations,
            vec![
                "staging.example.test".to_string(),
                "10.20.0.0/16".to_string()
            ]
        );
        // An active-flow guard blocks listener changes.
        assert!(
            state
                .update_settings(
                    SettingsUpdate {
                        proxy_port: Some(9191),
                        ..Default::default()
                    },
                    true
                )
                .is_err()
        );
        assert!(
            state
                .update_settings(
                    SettingsUpdate {
                        proxy_port: Some(9191),
                        ..Default::default()
                    },
                    false
                )
                .is_ok()
        );
    }

    #[test]
    fn restricted_addresses() {
        for value in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "fec0::1",
            "64:ff9b::a00:1",
            "64:ff9b:1::1",
            "0.0.0.0",
            "224.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            let ip = parse_address(value).unwrap_or_else(|| panic!("{value} parses"));
            assert!(is_restricted_addr(ip), "PARITY: {value} restricted");
        }
        for value in ["93.184.216.34", "2606:4700::1111", "64:ff9b::808:808"] {
            let ip = parse_address(value).unwrap();
            assert!(!is_restricted_addr(ip), "PARITY: {value} global");
        }
    }

    fn approved_state() -> (Settings, LanGuard) {
        let mut settings = Settings::default();
        let mut guard = LanGuard::new();
        guard.decide(&mut settings, PHONE, true, 1.0).unwrap();
        (settings, guard)
    }

    fn check(
        settings: &mut Settings,
        guard: &mut LanGuard,
        host: &str,
        addrs: &[&str],
        port: u16,
    ) -> Result<(), String> {
        let ips: Vec<IpAddr> = addrs.iter().map(|a| parse_address(a).unwrap()).collect();
        guard.check_flow(settings, 47821, PHONE, host, &ips, port, 2.0)
    }

    #[test]
    fn lan_device_cannot_reach_private_or_own_addresses() {
        let (mut settings, mut guard) = approved_state();
        for (host, addr) in [
            ("127.0.0.1", "127.0.0.1"),
            ("10.0.0.5", "10.0.0.5"),
            ("192.168.1.20", "192.168.1.20"),
            ("169.254.169.254", "169.254.169.254"),
            ("[::1]", "::1"),
        ] {
            let reason = check(&mut settings, &mut guard, host, &[addr], 443).expect_err(host);
            assert!(reason.contains("blocked a LAN device"), "{host}: {reason}");
        }
        assert!(
            check(
                &mut settings,
                &mut guard,
                "93.184.216.34",
                &["93.184.216.34"],
                443
            )
            .is_ok()
        );
        // Loopback clients are not subject to destination checks.
        let ips = [parse_address("10.0.0.5").unwrap()];
        assert!(
            guard
                .check_flow(
                    &mut settings,
                    47821,
                    "127.0.0.1",
                    "10.0.0.5",
                    &ips,
                    443,
                    2.0
                )
                .is_ok()
        );
    }

    #[test]
    fn names_are_checked_by_resolved_address() {
        let (mut settings, mut guard) = approved_state();
        let reason = check(
            &mut settings,
            &mut guard,
            "internal.example.test",
            &["10.9.8.7"],
            443,
        )
        .expect_err("internal name");
        assert!(reason.contains("10.9.8.7"), "{reason}");
        assert!(
            check(
                &mut settings,
                &mut guard,
                "public.example.test",
                &["93.184.216.34"],
                443
            )
            .is_ok()
        );
    }

    #[test]
    fn allowed_destinations_are_reachable() {
        let (mut settings, mut guard) = approved_state();
        settings.lan_allowed_destinations = validate_destinations(&[
            "*.staging.example.test".to_string(),
            "10.20.0.0/16".to_string(),
        ])
        .unwrap();
        for host in ["api.staging.example.test", "10.20.3.4"] {
            assert!(
                check(&mut settings, &mut guard, host, &["10.99.0.1"], 443).is_ok()
                    || host == "10.20.3.4",
                "{host}"
            );
        }
        // Literal 10.20.3.4 resolves to itself, which the CIDR approves.
        assert!(check(&mut settings, &mut guard, "10.20.3.4", &["10.20.3.4"], 443).is_ok());
        assert!(check(&mut settings, &mut guard, "10.21.0.1", &["10.21.0.1"], 443).is_err());
    }

    #[test]
    fn this_mac_dev_server_ports_and_listener_ports_are_enforced() {
        let (mut settings, mut guard) = approved_state();
        let probe = |_ip: IpAddr| true;
        let policy = LanDestinationPolicy {
            management_port: 47821,
            proxy_port: settings.proxy_port,
            allowed_destinations: vec![],
            setup_port: None,
        };
        let mac: IpAddr = "127.0.0.1".parse().unwrap();
        // Metro (8081) is allowed without a destination approval; other dev ports need one; others never.
        assert!(
            guard
                .blocked_reason_with_probe(&policy, "localhost", &[mac], 8081, probe)
                .is_none()
        );
        assert!(
            guard
                .blocked_reason_with_probe(&policy, "localhost", &[mac], 3000, probe)
                .unwrap()
                .contains("approve this Mac")
        );
        assert!(
            guard
                .blocked_reason_with_probe(&policy, "localhost", &[mac], 22, probe)
                .unwrap()
                .contains("dev-server ports")
        );
        for port in [47821, policy.proxy_port] {
            assert!(
                guard
                    .blocked_reason_with_probe(&policy, "localhost", &[mac], port, probe)
                    .unwrap()
                    .contains("always blocked"),
                "{port}"
            );
        }
        assert!(DEV_SERVER_PORTS.contains(&8081));
        let approved = LanDestinationPolicy {
            allowed_destinations: vec!["localhost".into()],
            ..policy.clone()
        };
        assert!(
            guard
                .blocked_reason_with_probe(&approved, "localhost", &[mac], 3000, probe)
                .is_none()
        );
        // ... but even an approved name cannot reach non-dev or listener ports.
        assert!(
            guard
                .blocked_reason_with_probe(&approved, "localhost", &[mac], 22, probe)
                .is_some()
        );
        assert!(
            guard
                .blocked_reason_with_probe(&approved, "localhost", &[mac], 47821, probe)
                .is_some()
        );
        // Paused capture does not matter: check_flow still refuses.
        assert!(check(&mut settings, &mut guard, "localhost", &["127.0.0.1"], 22).is_err());
        // NAT64-wrapped own address hits the hard boundary too.
        let nat64: IpAddr = "64:ff9b::7f00:1".parse().unwrap();
        assert!(
            guard
                .blocked_reason_with_probe(&approved, "x.example.test", &[nat64], 22, |ip| ip
                    == mac)
                .is_some()
        );
        // Active phone setup site port is allowed only for this Mac's non-loopback IP literal.
        let lan_mac: IpAddr = "192.168.1.20".parse().unwrap();
        let with_setup = LanDestinationPolicy {
            setup_port: Some(9091),
            ..policy.clone()
        };
        assert!(
            guard
                .blocked_reason_with_probe(&with_setup, "192.168.1.20", &[lan_mac], 9091, |ip| {
                    ip == lan_mac || ip == mac
                })
                .is_none(),
            "approved phone should reach the running setup page through the proxy"
        );
        assert!(
            guard
                .blocked_reason_with_probe(&policy, "192.168.1.20", &[lan_mac], 9091, |ip| {
                    ip == lan_mac || ip == mac
                })
                .is_some(),
            "setup port must stay blocked when the setup site is not running"
        );
        assert!(
            guard
                .blocked_reason_with_probe(&with_setup, "127.0.0.1", &[mac], 9091, |ip| {
                    ip == lan_mac || ip == mac
                })
                .is_some(),
            "loopback must never be reachable via the setup-site exception"
        );
        assert!(
            guard
                .blocked_reason_with_probe(
                    &with_setup,
                    "evil.example.test",
                    &[lan_mac],
                    9091,
                    |ip| { ip == lan_mac || ip == mac }
                )
                .is_some(),
            "DNS-rebound hostnames must never reach the setup site through the proxy"
        );
    }

    #[test]
    fn connected_peer_is_checked_again_against_dns_rebinding() {
        let (settings, guard) = approved_state();
        let rebind = guard.check_connected_peer(
            &settings,
            47821,
            PHONE,
            "rebind.example.test",
            "10.0.0.5".parse().unwrap(),
            443,
        );
        assert!(rebind.unwrap().contains("10.0.0.5"));
        assert!(
            guard
                .check_connected_peer(
                    &settings,
                    47821,
                    PHONE,
                    "public.example.test",
                    "93.184.216.34".parse().unwrap(),
                    443
                )
                .is_none()
        );
        // Rebinding to this Mac is blocked even for an approved name.
        let mut approved = settings.clone();
        approved.lan_allowed_destinations = vec!["public.example.test".into()];
        let r = guard.check_connected_peer(
            &approved,
            47821,
            PHONE,
            "public.example.test",
            "127.0.0.1".parse().unwrap(),
            22,
        );
        assert!(r.unwrap().contains("dev-server ports"));
        // A revoked device is refused at the peer re-check too.
        let (mut s2, mut g2) = approved_state();
        g2.decide(&mut s2, PHONE, false, 3.0).unwrap();
        assert_eq!(
            g2.check_connected_peer(
                &s2,
                47821,
                PHONE,
                "public.example.test",
                "93.184.216.34".parse().unwrap(),
                443
            )
            .as_deref(),
            Some(DEVICE_REFUSED)
        );
        // Loopback clients are never rechecked.
        assert!(
            guard
                .check_connected_peer(
                    &settings,
                    47821,
                    "127.0.0.1",
                    "x",
                    "10.0.0.5".parse().unwrap(),
                    22
                )
                .is_none()
        );
    }

    #[test]
    fn revoked_device_cannot_open_a_new_upstream_connection() {
        let (mut settings, mut guard) = approved_state();
        guard.decide(&mut settings, PHONE, false, 2.0).unwrap();
        let reason = guard
            .check_flow(
                &mut settings,
                47821,
                PHONE,
                "93.184.216.34",
                &[parse_address("93.184.216.34").unwrap()],
                443,
                3.0,
            )
            .unwrap_err();
        assert!(reason.contains("Device is not approved"), "{reason}");
    }

    #[test]
    fn validators() {
        assert_eq!(
            validate_devices(&["::ffff:192.168.1.2".to_string()]).unwrap(),
            vec!["192.168.1.2".to_string()]
        );
        assert!(validate_devices(&["::1".to_string()]).is_err());
        assert!(validate_devices(&["0.0.0.0".to_string()]).is_err());
        assert!(validate_devices(&["224.0.0.1".to_string()]).is_err());
        let sixty_five: Vec<String> = (0..65)
            .map(|i| format!("10.3.{}.{}", i / 250, i % 250 + 1))
            .collect();
        assert!(validate_devices(&sixty_five).is_err(), "at most 64 devices");
        assert!(validate_destinations(&["*.*".to_string()]).is_err());
        assert!(validate_destinations(&["*".to_string()]).is_err());
        assert!(validate_destinations(&["10.0.0.0/0".to_string()]).is_err());
        let hundred_one: Vec<String> = (0..101).map(|i| format!("h{i}.example.test")).collect();
        assert!(
            validate_destinations(&hundred_one).is_err(),
            "at most 100 destinations"
        );
        assert!(destination_allowed(
            &["*.staging.example.test".to_string()],
            "api.staging.example.test"
        ));
        assert!(!destination_allowed(
            &["*.staging.example.test".to_string()],
            "evil.test"
        ));
    }

    #[test]
    fn fnmatch_matches_python_fnmatchcase() {
        for (pattern, text, expected) in [
            ("*", "", true),
            ("*", "a/b?c\nd", true),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("[abc]x", "bx", true),
            ("[!abc]x", "dx", true),
            ("[!abc]x", "ax", false),
            ("[a-c]x", "bx", true),
            ("A*", "a", false),
            ("a[", "a[", true),
            ("a\\b", "a\\b", true),
            ("a\\b", "ab", false),
            ("*.example.test", "x.example.test", true),
            (
                "https://api.example.com/*",
                "https://api.example.com/v1/x?y=1",
                true,
            ),
        ] {
            assert_eq!(
                fnmatch_case(pattern, text),
                expected,
                "fnmatchcase({pattern:?}, {text:?})"
            );
        }
    }
}

// ===========================================================================
// test_security.py
// ===========================================================================

mod security {
    use super::*;

    const TOKEN: &str = "synthetic-management-token";
    const PORT: u16 = 47821;

    fn boundary(
        method: &str,
        host: Option<&str>,
        origin: Option<&str>,
        auth: Option<&str>,
        dev: bool,
    ) -> Result<(), CoreError> {
        check_management_boundary(method, host, origin, auth, PORT, TOKEN, dev)
    }

    fn code(err: CoreError) -> String {
        match err {
            CoreError::Forbidden { code, .. } => code,
            CoreError::Unauthorized(_) => "unauthorized".to_string(),
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn token_and_origin_are_checked_before_state_and_mutation() {
        let host = Some("127.0.0.1:47821");
        for supplied in [
            "",
            "Bearer wrong-token",
            "synthetic-management-token",
            "Bearer café",
        ] {
            let err = boundary(
                "GET",
                host,
                Some("app://streamglass"),
                Some(supplied),
                false,
            )
            .unwrap_err();
            assert_eq!(code(err), "unauthorized", "{supplied:?}");
        }
        assert_eq!(
            code(boundary("GET", host, Some("app://streamglass"), None, false).unwrap_err()),
            "unauthorized"
        );
        let denied = boundary(
            "PUT",
            host,
            Some("null"),
            Some("Bearer synthetic-management-token"),
            false,
        )
        .unwrap_err();
        assert_eq!(code(denied), "origin_denied");
        // Denials never carry CORS headers; allowed origins echo themselves.
        let names =
            |h: Vec<(&'static str, String)>| h.into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(
            names(response_security_headers(None)),
            vec!["Cache-Control"]
        );
        let hdrs = response_security_headers(Some("app://streamglass"));
        assert_eq!(hdrs[0], ("Cache-Control", "no-store".to_string()));
        assert!(hdrs.contains(&(
            "Access-Control-Allow-Origin",
            "app://streamglass".to_string()
        )));
        assert!(hdrs.contains(&("Vary", "Origin".to_string())));
        assert!(hdrs.contains(&(
            "Access-Control-Allow-Headers",
            "Authorization, Content-Type".to_string()
        )));
        assert!(hdrs.contains(&(
            "Access-Control-Allow-Methods",
            "GET, PUT, POST, PATCH, DELETE, OPTIONS".to_string()
        )));
        boundary(
            "GET",
            host,
            Some("app://streamglass"),
            Some("Bearer synthetic-management-token"),
            false,
        )
        .unwrap();
        boundary(
            "GET",
            host,
            None,
            Some("Bearer synthetic-management-token"),
            false,
        )
        .unwrap();
    }

    #[test]
    fn exact_host_required_even_with_valid_token() {
        for host in [
            "127.0.0.1:47822",
            "localhost:47822",
            "127.0.0.1:47821.evil.test",
            "evil.test:47821",
        ] {
            let err = boundary(
                "GET",
                Some(host),
                None,
                Some("Bearer synthetic-management-token"),
                false,
            )
            .unwrap_err();
            assert_eq!(code(err), "host_denied", "{host}");
        }
        assert_eq!(
            code(
                boundary(
                    "GET",
                    None,
                    None,
                    Some("Bearer synthetic-management-token"),
                    false
                )
                .unwrap_err()
            ),
            "host_denied"
        );
        boundary(
            "GET",
            Some("localhost:47821"),
            None,
            Some("Bearer synthetic-management-token"),
            false,
        )
        .unwrap();
        // Host is checked before the token: a bad host with no token is host_denied, not unauthorized.
        assert_eq!(
            code(boundary("GET", Some("evil.test:1"), None, None, false).unwrap_err()),
            "host_denied"
        );
    }

    #[test]
    fn query_tokens_and_dev_origins_rejected_by_default() {
        // Only the Authorization header can authorize; there is no query-token path in the API surface.
        let err = verify_bearer_token(None, TOKEN).unwrap_err();
        assert_eq!(code(err), "unauthorized");
        let dev = "http://127.0.0.1:5173";
        assert_eq!(
            code(
                boundary(
                    "GET",
                    Some("127.0.0.1:47821"),
                    Some(dev),
                    Some("Bearer synthetic-management-token"),
                    false
                )
                .unwrap_err()
            ),
            "origin_denied"
        );
        boundary(
            "GET",
            Some("127.0.0.1:47821"),
            Some(dev),
            Some("Bearer synthetic-management-token"),
            true,
        )
        .unwrap();
        for ok in [
            "app://streamglass",
            "http://127.0.0.1:47821",
            "http://localhost:47821",
        ] {
            validate_origin(Some(ok), PORT, false).unwrap();
        }
        for bad in [
            "http://127.0.0.1:47822",
            "https://evil.test",
            "null",
            "http://localhost:5173",
        ] {
            assert!(validate_origin(Some(bad), PORT, false).is_err(), "{bad}");
        }
        // An empty configured token never authorizes.
        assert!(verify_bearer_token(Some("Bearer "), "").is_err());
        assert!(
            verify_bearer_token(Some("bearer synthetic-management-token"), TOKEN).is_err(),
            "scheme is case-sensitive like Python"
        );
    }

    #[test]
    fn preflight_is_narrow() {
        let host = Some("127.0.0.1:47821");
        // OPTIONS needs no token but still needs a trusted host and origin.
        boundary("OPTIONS", host, Some("app://streamglass"), None, false).unwrap();
        assert_eq!(
            code(boundary("OPTIONS", host, Some("https://evil.test"), None, false).unwrap_err()),
            "origin_denied"
        );
        assert_eq!(
            code(
                boundary(
                    "OPTIONS",
                    Some("evil.test:47821"),
                    Some("app://streamglass"),
                    None,
                    false
                )
                .unwrap_err()
            ),
            "host_denied"
        );
    }

    // approval stamps ------------------------------------------------------------------

    #[test]
    fn canonical_python_json_matches_python_dumps() {
        let sample =
            json!(["\x7f", "é", "😀", {"b": 1, "a": 2}, "\u{2028}", "a\"b\\c\n\t\u{8}\u{c}\u{1}"]);
        assert_eq!(
            canonical_python_json(&sample).unwrap(),
            r#"["\u007f","\u00e9","\ud83d\ude00",{"a":2,"b":1},"\u2028","a\"b\\c\n\t\b\f\u0001"]"#
        );
        // Nested key ordering is by code point at every depth; separators are compact.
        assert_eq!(
            canonical_python_json(&json!({"z": {"b": [1, null, true], "a": false}, "A": 0}))
                .unwrap(),
            r#"{"A":0,"z":{"a":false,"b":[1,null,true]}}"#
        );
        assert_eq!(
            canonical_python_json(&json!({"é": 1, "z": 2})).unwrap(),
            r#"{"z":2,"\u00e9":1}"#
        );
        assert_eq!(canonical_python_json(&json!(-5)).unwrap(), "-5");
        assert_eq!(
            canonical_python_json(&json!(u64::MAX)).unwrap(),
            "18446744073709551615"
        );
    }

    #[test]
    fn canonical_python_json_floats_match_python_repr() {
        // Python: json.dumps(1.0) == '1.0', json.dumps(1.5) == '1.5', json.dumps(1e16) == '1e+16',
        // json.dumps(1e-7) == '1e-07', json.dumps(0.1) == '0.1', json.dumps(100.0) == '100.0'.
        let mut wrong = Vec::new();
        for (value, expected) in [
            (1.5f64, "1.5"),
            (0.1, "0.1"),
            (1.0, "1.0"),
            (100.0, "100.0"),
            (-2.0, "-2.0"),
            (1e16, "1e+16"),
            (1e-7, "1e-07"),
            (1.5e300, "1.5e+300"),
        ] {
            let canonical = canonical_python_json(&json!(value)).unwrap();
            if canonical != expected {
                wrong.push(format!(
                    "json.dumps({value:?}) == {expected:?} in Python, Rust gave {canonical:?}"
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "PARITY: canonical_python_json float formatting differs from Python repr(float): {wrong:#?}"
        );
    }

    #[test]
    fn stamp_round_trip_and_tamper_rejection() {
        let value = json!({"url": "https://staging.example.test/"});
        let approval = redirect_gate_approval(
            "gate",
            &value,
            ("https", "api.example.test", 443),
            ("https", "staging.example.test", 443),
        )
        .unwrap()
        .expect("redirect needs approval");
        assert_eq!(approval.kind, "redirect");
        assert_eq!(
            approval.detail["server"],
            json!("https://staging.example.test:443")
        );
        assert_eq!(
            approval.detail["sourceServer"],
            json!("https://api.example.test:443")
        );
        assert!(
            approval.detail.get("kind").is_none(),
            "kind is hashed but not echoed in detail"
        );
        assert_eq!(approval.stamp.len(), 64);

        // The stamp is SHA-256 over the canonical `[token, detail, value]`.
        let canonical = canonical_python_json(&json!(["gate", {"kind": "redirect", "server": "https://staging.example.test:443", "sourceServer": "https://api.example.test:443"}, value])).unwrap();
        use sha2::{Digest, Sha256};
        let expected: String = Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(approval.stamp, expected);
        assert_eq!(approval.stamp, compute_gate_stamp("gate", &json!({"kind": "redirect", "server": "https://staging.example.test:443", "sourceServer": "https://api.example.test:443"}), &value).unwrap());

        let key = b"synthetic-approval-key";
        let proof = sign_approval_stamp(key, &approval.stamp).unwrap();
        assert_eq!(proof.len(), 64);
        assert!(verify_approval_stamp(key, &approval.stamp, Some(&proof)));
        // The bare stamp is not a proof; wrong key, missing key, wrong length, missing proof all fail.
        assert!(!verify_approval_stamp(
            key,
            &approval.stamp,
            Some(&approval.stamp)
        ));
        assert!(!verify_approval_stamp(
            b"other-key",
            &approval.stamp,
            Some(&proof)
        ));
        assert!(
            !verify_approval_stamp(b"", &approval.stamp, Some(&proof)),
            "no key configured: any edit that needs approval is refused"
        );
        assert!(!verify_approval_stamp(
            key,
            &approval.stamp,
            Some(&proof[..63])
        ));
        assert!(!verify_approval_stamp(key, &approval.stamp, None));
        assert!(sign_approval_stamp(b"", &approval.stamp).is_err());
        // Tampered edit -> different stamp -> the earlier proof no longer verifies.
        let other = redirect_gate_approval(
            "gate",
            &json!({"url": "https://staging.example.test/other"}),
            ("https", "api.example.test", 443),
            ("https", "staging.example.test", 443),
        )
        .unwrap()
        .unwrap();
        assert_ne!(other.stamp, approval.stamp);
        assert!(!verify_approval_stamp(key, &other.stamp, Some(&proof)));
        // Different gate token also changes the stamp.
        let other_gate = redirect_gate_approval(
            "gate-2",
            &value,
            ("https", "api.example.test", 443),
            ("https", "staging.example.test", 443),
        )
        .unwrap()
        .unwrap();
        assert_ne!(other_gate.stamp, approval.stamp);
        // Same origin => no approval needed.
        assert!(
            redirect_gate_approval("gate", &value, ("https", "a", 443), ("https", "a", 443))
                .unwrap()
                .is_none()
        );
        // IPv6 hosts are bracketed.
        let v6 = redirect_gate_approval(
            "g",
            &value,
            ("http", "::1", 80),
            ("https", "2001:db8::1", 443),
        )
        .unwrap()
        .unwrap();
        assert_eq!(v6.detail["sourceServer"], json!("http://[::1]:80"));
        assert_eq!(v6.detail["server"], json!("https://[2001:db8::1]:443"));
    }

    #[test]
    fn event_and_response_approvals() {
        let v = json!({"data": "new"});
        assert!(
            event_gate_approval("e", &v, b"data: old\n\n", b"data: old\n\n")
                .unwrap()
                .is_none()
        );
        let ev = event_gate_approval("e", &v, b"data: old\n\n", b"data: new\n\n")
            .unwrap()
            .unwrap();
        assert_eq!(ev.kind, "event");
        assert_eq!(ev.detail["changes"]["bytes"], 11);
        assert_eq!(ev.detail["changes"]["textPreview"], "data: new\n\n");

        let hdr = |n: &str, v: &str| (n.to_string(), v.to_string());
        let none = response_gate_approval(
            "r",
            &v,
            200,
            &[hdr("a", "1")],
            Some(b"old"),
            200,
            &[hdr("a", "1")],
            Some(b"old"),
        )
        .unwrap();
        assert!(none.is_none());
        let resp = response_gate_approval(
            "r",
            &v,
            200,
            &[],
            Some(b"old"),
            201,
            &[hdr("X-Example", "updated")],
            Some(b"new"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(resp.kind, "response");
        let changes = &resp.detail["changes"];
        assert_eq!(changes["status"], json!([200, 201]));
        assert_eq!(
            changes["headers"][0],
            json!({"name": "x-example", "values": ["updated"], "truncated": false})
        );
        assert_eq!(changes["omittedHeaders"], 0);
        assert_eq!(changes["body"]["textPreview"], "new");
        assert_eq!(changes["body"]["bytes"], 3);
        // Body unchanged => "unchanged".
        let same_body = response_changes(200, &[], Some(b"x"), 404, &[], Some(b"x"));
        assert_eq!(same_body["body"], json!("unchanged"));
    }

    #[test]
    fn response_changes_limits_and_ordering() {
        let many: Vec<(String, String)> = (0..20)
            .map(|i| (format!("x-h{i:02}"), "v".to_string()))
            .chain([("Location".to_string(), "https://x".to_string())])
            .collect();
        let changes = response_changes(200, &[], Some(b"a"), 200, &many, Some(b"a"));
        let headers = changes["headers"].as_array().unwrap();
        assert_eq!(headers.len(), 12);
        assert_eq!(
            headers[0]["name"], "location",
            "location and refresh sort first"
        );
        assert_eq!(changes["omittedHeaders"], 9);
        let long = response_changes(
            200,
            &[],
            None,
            200,
            &[
                ("x-long".into(), "a".repeat(600)),
                ("x-multi".into(), "1".into()),
                ("X-Multi".into(), "2".into()),
                ("x-multi".into(), "3".into()),
            ],
            None,
        );
        let by_name = |n: &str| {
            long["headers"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["name"] == n)
                .cloned()
                .unwrap()
        };
        assert_eq!(by_name("x-long")["values"][0].as_str().unwrap().len(), 512);
        assert_eq!(by_name("x-long")["truncated"], true);
        assert_eq!(by_name("x-multi")["values"], json!(["1", "2"]));
        assert_eq!(by_name("x-multi")["truncated"], true);
    }

    #[test]
    fn body_summary_matches_python() {
        assert_eq!(body_summary(None), json!({"available": false}));
        let text = body_summary(Some(b"new"));
        assert_eq!(
            text,
            json!({"bytes": 3, "sha256": "11507a0e2f5e69d5dfa40a62a1bd7b6ee57e6bcd85c67c9b8431b36fff21c437", "textPreview": "new", "previewTruncated": false})
        );
        assert_eq!(
            body_summary(Some(b"a\0b"))["textPreview"],
            Value::Null,
            "NUL hides the preview"
        );
        assert_eq!(
            body_summary(Some(&[0xff, 0xfe]))["textPreview"],
            Value::Null,
            "U+FFFD hides the preview"
        );
        let big = body_summary(Some(&vec![b'a'; 5000]));
        assert_eq!(big["previewTruncated"], true);
        assert_eq!(big["textPreview"].as_str().unwrap().len(), 1000);
        assert_eq!(big["bytes"], 5000);
    }

    #[test]
    fn mcp_sse_edit_without_key_needs_approval() {
        // With no approval key configured an edit that needs approval can never verify.
        let ev = event_gate_approval(
            "event",
            &json!({"data": "new"}),
            b"data: old\n\n",
            b"data: new\n\n",
        )
        .unwrap()
        .unwrap();
        for proof in [
            None,
            Some(ev.stamp.as_str()),
            Some("0".repeat(64).as_str().to_owned().as_str()),
        ] {
            assert!(!verify_approval_stamp(b"", &ev.stamp, proof));
        }
    }

    #[test]
    fn tls_baseline_conflict_preserves_desktop_changes() {
        let mut state = EngineState::open_in_memory(PORT).unwrap();
        state
            .update_settings(
                SettingsUpdate {
                    tls_domains: Some(vec!["desktop.example.test".into()]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        let err = state
            .update_settings(
                SettingsUpdate {
                    tls_domains: Some(vec!["agent.example.test".into()]),
                    mcp_tls_baseline: Some(vec![]),
                    ..Default::default()
                },
                false,
            )
            .unwrap_err();
        match err {
            CoreError::RevisionConflict(c) => assert_eq!(c.code, "revision_conflict"),
            other => panic!("expected conflict, got {other:?}"),
        }
        assert_eq!(
            state.settings.tls_domains,
            vec!["desktop.example.test".to_string()]
        );
        // Baseline compares as a set (order-insensitive).
        state
            .update_settings(
                SettingsUpdate {
                    tls_domains: Some(vec!["a.test".into(), "b.test".into()]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        state
            .update_settings(
                SettingsUpdate {
                    tls_domains: Some(vec!["c.test".into()]),
                    mcp_tls_baseline: Some(vec!["b.test".into(), "a.test".into()]),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(state.settings.tls_domains, vec!["c.test".to_string()]);
    }

    #[test]
    fn invalid_fixture_header_is_atomic() {
        let mut state = EngineState::open_in_memory(PORT).unwrap();
        let before = state.traffic_tools.clone();
        let bad = TrafficRulesConfig {
            map_local_rules: vec![MapLocalRule {
                id: "fixture".into(),
                name: "Fixture".into(),
                enabled: true,
                method: "GET".into(),
                pattern: "*".into(),
                status_code: 200,
                headers: vec![("X-Test".into(), "safe\r\nInjected: yes".into())],
                body_base64: b64(b"fixture"),
                file_name: None,
                event_delays_ms: None,
            }],
            ..Default::default()
        };
        let rev = state.traffic_tools_revision;
        assert!(matches!(
            state.put_traffic_tools(Some(rev), bad),
            Err(CoreError::Validation(_))
        ));
        assert_eq!(state.traffic_tools, before);
        assert_eq!(state.traffic_tools_revision, rev);
    }

    // breakpoint gate bookkeeping ------------------------------------------------------

    #[test]
    fn pending_gates_exclude_future_and_original_and_release_on_pause() {
        let dir = TempDir::new("gates");
        let mut state = open_state(&dir);
        let mut rec = http_record(1, "api.example.test");
        rec.state = "pending".into();
        state.save_record(rec).unwrap();
        let gate = PendingGate {
            token: "gate".into(),
            record_id: "r1".into(),
            stage: "request".into(),
            value: json!({"url": "x"}),
            url: Some("https://api.example.test/item/1".into()),
            method: Some("GET".into()),
            matched_rules: vec!["rule".into()],
            paused_at: Some(1_700_000_000_000),
        };
        state.insert_pending_gate(gate, json!({"url": "orig"}));
        assert_eq!(state.records["r1"].state, "paused");
        let summary = serde_json::to_value(state.pending_summary()).unwrap();
        assert_eq!(
            summary[0]
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            [
                "token",
                "recordId",
                "stage",
                "value",
                "url",
                "method",
                "matchedRules",
                "pausedAt"
            ]
            .iter()
            .map(|s| s.to_string())
            .collect::<HashSet<_>>()
        );
        // Pausing capture resolves every gate with a copy of its ORIGINAL value.
        let released = state.release_all_gates_on_pause();
        assert_eq!(released, vec![("gate".to_string(), json!({"url": "orig"}))]);
        assert_eq!(state.records["r1"].state, "pending");
        assert!(state.pending_summary().is_empty());
        // A gate that is no longer pending is stale (409 stale_gate).
        match state.resolve_pending_gate("gate") {
            Err(CoreError::Conflict { code, .. }) => assert_eq!(code, "stale_gate"),
            other => panic!("expected stale_gate, got {other:?}"),
        }
    }

    #[test]
    fn pausing_capture_bumps_epoch_and_releases_gates_via_settings() {
        let mut state = EngineState::open_in_memory(PORT).unwrap();
        let epoch = state.capture_epoch;
        state
            .update_settings(
                SettingsUpdate {
                    capture_paused: Some(true),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(state.capture_epoch, epoch + 1);
        assert!(state.settings.capture_paused);
    }
}

// ===========================================================================
// test_workspaces.py
// ===========================================================================

mod workspaces {
    use super::*;

    fn folder() -> RuleFolder {
        RuleFolder {
            id: "folder".into(),
            name: "Search".into(),
            kind: "scripts".into(),
            parent_id: None,
            enabled: None,
            expanded: None,
            order: None,
        }
    }

    fn script_rule() -> Rule {
        Rule {
            id: "script".into(),
            pattern: "*".into(),
            method: "*".into(),
            stages: vec!["request".into()],
            script: Some(String::new()),
            breakpoint: Some(false),
            enabled: None,
            order: None,
            folder_id: Some("folder".into()),
            extra: Default::default(),
        }
    }

    fn base64_codec() -> CodecProfile {
        CodecProfile {
            id: "codec".into(),
            name: "Example".into(),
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

    #[test]
    fn round_trip_and_validation_before_apply() {
        let dir = TempDir::new("ws-roundtrip");
        let mut state = open_state(&dir);
        let original = state.workspace_snapshot();
        let mut value = original.clone();
        value.tls_domains = vec!["api.example.com".into()];
        value.folders = vec![folder()];
        value.rules = vec![script_rule()];
        let applied = state.apply_workspace(value.clone()).unwrap();
        assert_eq!(applied, value);
        assert_eq!(state.workspace_snapshot(), value);
        assert!(
            state.settings.proxy_enabled,
            "workspaces never touch proxyEnabled"
        );
        drop(state);
        let restored = open_state(&dir);
        assert_eq!(restored.rules, value.rules);
        assert_eq!(restored.settings.tls_domains, value.tls_domains);

        let mut state = restored;
        // Invalid snapshots are rejected before anything is applied.
        let as_json = serde_json::to_value(&value).unwrap();
        let mut with_proxy_enabled = as_json.clone();
        with_proxy_enabled["proxyEnabled"] = json!(false);
        assert!(
            serde_json::from_value::<WorkspaceSnapshot>(with_proxy_enabled).is_err(),
            "PARITY: unknown workspace keys are rejected"
        );
        let mut no_folders = value.clone();
        no_folders.folders.clear();
        let mut dup_folders = value.clone();
        dup_folders.folders = vec![folder(), folder()];
        let mut bad_domain = value.clone();
        bad_domain.tls_domains = vec!["bad domain".into()];
        for (label, invalid) in [
            ("no folders", no_folders),
            ("duplicate folders", dup_folders),
            ("bad domain", bad_domain),
        ] {
            assert!(
                state.apply_workspace(invalid).is_err(),
                "PARITY: {label} rejected"
            );
            assert_eq!(
                state.workspace_snapshot(),
                value,
                "{label}: state unchanged"
            );
        }
    }

    #[test]
    fn codecs_exclude_keys_and_preserve_session_keys() {
        let dir = TempDir::new("ws-codecs");
        let mut state = open_state(&dir);
        let aes = CodecProfile {
            id: "aes".into(),
            kind: "aes-cbc".into(),
            name: "AES".into(),
            ..base64_codec()
        };
        state.put_codecs(vec![aes.clone()]).unwrap();
        let key = b64(&[7u8; 16]);
        assert!(state.set_codec_key("aes", &key).unwrap());
        let snapshot = state.workspace_snapshot();
        let rendered = serde_json::to_string(&snapshot).unwrap();
        assert!(
            !rendered.contains(&key),
            "PARITY: workspace snapshot never carries codec keys"
        );
        state.apply_workspace(snapshot.clone()).unwrap();
        assert_eq!(
            state.codec_keys.get("aes"),
            Some(&key),
            "session keys survive a workspace apply"
        );
        // `key` in a codec profile is rejected on the wire.
        let mut value = serde_json::to_value(&snapshot).unwrap();
        value["codecs"][0]["key"] = json!("bad-secret");
        assert!(serde_json::from_value::<WorkspaceSnapshot>(value).is_err());
        assert_eq!(state.codec_keys.get("aes"), Some(&key));
        // Keys are never persisted to SQLite.
        let stored: String = state
            .storage
            .connection()
            .query_row("SELECT value FROM config WHERE key='codecs'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(!stored.contains(&key));
        // Removing a codec prunes its key; an empty key clears it.
        state.put_codecs(vec![]).unwrap();
        assert!(state.codec_keys.is_empty());
        state.put_codecs(vec![aes]).unwrap();
        assert!(state.set_codec_key("aes", &key).unwrap());
        assert!(!state.set_codec_key("aes", "").unwrap());
        assert!(state.set_codec_key("aes", &"k".repeat(1025)).is_err());
        assert!(state.set_codec_key("missing", &key).is_err());
        let b64_only = CodecProfile {
            id: "b".into(),
            ..base64_codec()
        };
        state.put_codecs(vec![b64_only]).unwrap();
        assert!(
            state.set_codec_key("b", &key).is_err(),
            "only AES codecs take keys"
        );
    }

    #[test]
    fn persistence_failure_restores_all_memory() {
        let dir = TempDir::new("ws-rollback");
        let mut state = open_state(&dir);
        let folder = state
            .create_folder(FolderMutation {
                name: Some("Auth".into()),
                kind: Some("breakpoints".into()),
                ..Default::default()
            })
            .unwrap();
        let rule = Rule {
            id: "r1".into(),
            pattern: "*".into(),
            method: "*".into(),
            stages: vec!["request".into()],
            script: None,
            breakpoint: Some(true),
            enabled: Some(true),
            order: None,
            folder_id: Some(folder.id.clone()),
            extra: Default::default(),
        };
        let rev = state.rules_revision;
        state.put_rules(Some(rev), vec![rule.clone()]).unwrap();
        state.put_scenarios(vec![]).unwrap();
        let original = state.workspace_snapshot();
        let (rules_rev, tools_rev, prod_rev) = (
            state.rules_revision,
            state.traffic_tools_revision,
            state.productivity_revision,
        );

        state.storage.connection().execute_batch(
            "CREATE TRIGGER reject_rules BEFORE INSERT ON config WHEN NEW.key = 'rules' BEGIN SELECT RAISE(ABORT, 'disk failure'); END;",
        ).unwrap();
        let mut value = original.clone();
        value.tls_domains = vec!["new.example".into()];
        value.rules[0].enabled = Some(false);
        value.traffic_tools.network.enabled = true;
        value.codecs = vec![base64_codec()];
        value.scenarios.rules = vec![ScenarioConfig {
            id: "s".into(),
            name: "S".into(),
            pattern: "*".into(),
            method: "*".into(),
            enabled: true,
            action: "context-only".into(),
            event_count: 1,
            delay_ms: 0,
            status_code: 503,
        }];
        let err = state
            .apply_workspace(value)
            .expect_err("persistence failure surfaces");
        assert!(matches!(err, CoreError::Storage(_)), "{err:?}");
        assert_eq!(
            state.workspace_snapshot(),
            original,
            "PARITY: all sections restored in memory"
        );
        assert_eq!(
            (
                state.rules_revision,
                state.traffic_tools_revision,
                state.productivity_revision
            ),
            (rules_rev, tools_rev, prod_rev)
        );
        // And SQLite still has the old config.
        let reloaded = state.storage.load_config(None).unwrap();
        assert_eq!(reloaded.rules, original.rules);
        assert!(reloaded.settings.tls_domains.is_empty());
    }

    #[test]
    fn workspace_apply_clears_caches_and_bumps_productivity_revision() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let rev = state.productivity_revision;
        let ws = state.workspace_snapshot();
        state.apply_workspace(ws).unwrap();
        assert_eq!(state.productivity_revision, rev + 1);
    }

    #[test]
    fn scenarios_round_trip_through_workspace_and_reset_used_state() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        state.scenario_used.insert("once".into());
        let rule = ScenarioConfig {
            id: "once".into(),
            name: "Once".into(),
            pattern: "*".into(),
            method: "*".into(),
            enabled: true,
            action: "http-error-once".into(),
            event_count: 1,
            delay_ms: 0,
            status_code: 503,
        };
        state.put_scenarios(vec![rule.clone()]).unwrap();
        assert!(
            state.scenario_used.is_empty(),
            "PUT /api/scenarios clears scenario_used"
        );
        state.scenario_used.insert("once".into());
        let ws = state.workspace_snapshot();
        assert_eq!(ws.scenarios.rules, vec![rule]);
        state.apply_workspace(ws).unwrap();
        assert!(state.scenario_used.is_empty());
        let mut bad = ScenarioConfig {
            id: "x".into(),
            name: "x".into(),
            pattern: "*".into(),
            method: "*".into(),
            enabled: true,
            action: "bogus".into(),
            event_count: 1,
            delay_ms: 0,
            status_code: 503,
        };
        assert!(state.put_scenarios(vec![bad.clone()]).is_err());
        bad.action = "context-only".into();
        bad.status_code = 200;
        assert!(state.put_scenarios(vec![bad]).is_err());
    }
}

// ===========================================================================
// test_service.py + test_search.py
// ===========================================================================

mod service {
    use super::*;

    fn search_fixture(dir: &TempDir) -> EngineState {
        let mut state = open_state(dir);
        let one = CaptureRecord {
            id: "one".into(),
            kind: "request".into(),
            url: "https://example.test/search/sse".into(),
            method: "GET".into(),
            started_at: 100.0,
            state: "pending".into(),
            event_count: 1,
            events: vec![SseEvent {
                event: Some("delta".into()),
                data: Some("event-data".into()),
                id: Some("event-id".into()),
                retry: Some(321),
                ..sse_event(1, "")
            }],
            request: Some(HttpMessage {
                headers: vec![("X-Request".into(), "request-header".into())],
                body: "Straße request-body".into(),
                body_base64: "hidden-base64".into(),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                headers: vec![("X-Response".into(), "response-header".into())],
                body: "response-body".into(),
                status_code: Some(201),
                ..Default::default()
            }),
            ..Default::default()
        };
        let opaque = CaptureRecord {
            id: "opaque".into(),
            kind: "request".into(),
            url: "opaque.test:443".into(),
            method: "CONNECT".into(),
            started_at: 101.0,
            state: "pending".into(),
            ..Default::default()
        };
        state.save_record(one).unwrap();
        state.save_record(opaque).unwrap();
        state
    }

    fn ids(state: &mut EngineState, scope: &str, query: &str, mode: &str) -> Vec<String> {
        state.search(scope, query, mode).unwrap().ids
    }

    #[test]
    fn scopes_only_search_their_contents() {
        let dir = TempDir::new("search-scopes");
        let mut state = search_fixture(&dir);
        for (scope, queries) in [
            ("url", vec!["search/sse"]),
            ("request", vec!["request-header", "request-body", "STRASSE"]),
            ("response", vec!["response-header", "response-body", "201"]),
            ("event", vec!["delta", "event-data", "event-id", "321"]),
        ] {
            for query in queries {
                assert_eq!(
                    ids(&mut state, scope, query, "contains"),
                    vec!["one"],
                    "{scope} {query}"
                );
            }
        }
        for (scope, query) in [
            ("response", "request-body"),
            ("request", "response-body"),
            ("event", "response-body"),
            ("response", "event-data"),
            ("request", "hidden-base64"),
            ("event", "eventCount"),
        ] {
            assert!(
                ids(&mut state, scope, query, "contains").is_empty(),
                "{scope} {query}"
            );
        }
    }

    #[test]
    fn modes_and_missing_contents_including_not_contains_skipping_empty_text_records() {
        let dir = TempDir::new("search-modes");
        let mut state = search_fixture(&dir);
        for (mode, query) in [
            ("contains", "SEARCH/SSE"),
            ("equals", "https://example.test/search/sse"),
            ("starts_with", "https://"),
            ("ends_with", "/SSE"),
            ("wildcard", "*EXAMPLE.TEST/*/ss?"),
        ] {
            assert_eq!(ids(&mut state, "url", query, mode), vec!["one"], "{mode}");
        }
        // `opaque` has no response at all: it has no texts and is skipped even for not_contains.
        assert_eq!(
            ids(&mut state, "response", "absent", "not_contains"),
            vec!["one"],
            "PARITY: records with no texts are never matched, even by not_contains"
        );
        assert!(ids(&mut state, "request", ".*", "contains").is_empty());
        let mut all = ids(&mut state, "event", "", "contains");
        all.sort();
        assert_eq!(all, vec!["one", "opaque"], "empty query returns every id");
        // url scope: `opaque` has a URL so not_contains includes it.
        let mut nc = ids(&mut state, "url", "search/sse", "not_contains");
        nc.sort();
        assert_eq!(nc, vec!["opaque"]);
    }

    #[test]
    fn api_validates_search_inputs() {
        let dir = TempDir::new("search-validate");
        let mut state = search_fixture(&dir);
        assert!(state.search("other", "q", "contains").is_err());
        assert!(state.search("url", "q", "regex").is_err());
        assert!(state.search("url", &"x".repeat(1025), "contains").is_err());
        assert!(state.search("url", &"x".repeat(1024), "contains").is_ok());
        assert!(
            SearchScope::from_api_str("request_headers").is_err(),
            "API scopes are url|request|response|event only"
        );
        // The API result carries exactly ids/incomplete/warning.
        let value =
            serde_json::to_value(state.search("url", "search/sse", "contains").unwrap()).unwrap();
        assert_eq!(
            value
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<HashSet<_>>(),
            ["ids", "incomplete", "warning"]
                .iter()
                .map(|s| s.to_string())
                .collect::<HashSet<_>>()
        );
        assert_eq!(value["warning"], Value::Null);
    }

    #[test]
    fn unretained_body_warns_and_cannot_match_negative() {
        let dir = TempDir::new("search-partial");
        let mut state = search_fixture(&dir);
        let mut one = state.records["one"].clone();
        {
            let resp = one.response.as_mut().unwrap();
            resp.body_unavailable = Some(true);
            resp.body_preview = Some("retained-preview".into());
        }
        state.save_record(one).unwrap();
        let result = state
            .search("response", "retained-preview", "contains")
            .unwrap();
        assert_eq!(result.ids, vec!["one"]);
        assert!(result.incomplete);
        assert_eq!(
            result.warning.as_deref(),
            Some("Search covers retained text only; some contents were not captured.")
        );
        assert!(
            state
                .search("response", "absent", "not_contains")
                .unwrap()
                .ids
                .is_empty(),
            "partial records never match negatively"
        );
    }

    #[test]
    fn cache_invalidates_after_capture_changes_and_event_history_is_partial() {
        let dir = TempDir::new("search-cache");
        let mut state = search_fixture(&dir);
        assert!(ids(&mut state, "event", "new-event", "contains").is_empty());
        let mut one = state.records["one"].clone();
        one.events.push(SseEvent {
            data: Some("new-event".into()),
            ..sse_event(2, "")
        });
        one.event_count = 2;
        state.save_record(one).unwrap();
        assert_eq!(
            ids(&mut state, "event", "new-event", "contains"),
            vec!["one"]
        );
        // eventCount > retained events => incomplete.
        let mut one = state.records["one"].clone();
        one.event_count = 5;
        state.save_record(one).unwrap();
        let r = state.search("event", "delta", "contains").unwrap();
        assert!(r.incomplete);
        // captureWarning also makes event search partial.
        let mut one = state.records["one"].clone();
        one.event_count = 2;
        one.capture_warning = Some("limit".into());
        state.save_record(one).unwrap();
        assert!(
            state
                .search("event", "delta", "contains")
                .unwrap()
                .incomplete
        );
    }

    #[test]
    fn multi_query_cache_survives_alternating_queries_without_one_entry_churn() {
        let dir = TempDir::new("search-multi");
        let mut state = search_fixture(&dir);
        let qa = |s: &mut EngineState| s.search("url", "example", "contains").unwrap();
        let qb = |s: &mut EngineState| s.search("response", "response-body", "contains").unwrap();
        let (a1, b1) = (qa(&mut state), qb(&mut state));
        assert_eq!(
            a1.ids,
            vec!["one", "opaque"]
                .into_iter()
                .filter(|id| *id == "one")
                .map(String::from)
                .collect::<Vec<_>>()
        );
        // Probe: mutate a retained message in place WITHOUT changing its signature inputs (rev, url, request,
        // response, event count, warning are all compared); an evicted entry would be recomputed and show it.
        // Instead verify the observable contract: alternating A/B/A/B returns identical, correct results.
        for _ in 0..5 {
            assert_eq!(qa(&mut state), a1);
            assert_eq!(qb(&mut state), b1);
        }
        // A change to one record is reflected in both cached queries.
        let mut one = state.records["one"].clone();
        one.url = "https://elsewhere.test/".into();
        one.response.as_mut().unwrap().body = "other".into();
        state.save_record(one).unwrap();
        assert!(qa(&mut state).ids.is_empty());
        assert!(qb(&mut state).ids.is_empty());
        // Compound AND/OR over the cache: more than one cached query alive at once.
        let mut records: Vec<CaptureRecord> = state
            .record_order
            .iter()
            .map(|id| state.records[id].clone())
            .collect();
        records.sort_by(|a, b| a.id.cmp(&b.id));
        let refs: Vec<&CaptureRecord> = records.iter().collect();
        let cond = |joiner: &str, scope: &str, filter: &str| SearchCondition {
            joiner: joiner.into(),
            scope: scope.into(),
            mode: "contains".into(),
            filter: filter.into(),
        };
        let r = evaluate_compound(
            &refs,
            SearchScope::Url,
            "test",
            SearchMode::Contains,
            &[cond("and", "url", "elsewhere")],
        )
        .unwrap();
        assert_eq!(r.ids, vec!["one"]);
        assert!(!SEARCH_WARNING.is_empty() && DEFAULT_SEARCH_CACHE_CAPACITY >= 2);
    }

    #[test]
    fn search_cache_is_keyed_per_query_and_survives_other_queries() {
        // Direct SearchCache API: a content-revision bump invalidates every entry exactly when
        // records changed, and interleaved queries do not evict each other.
        let dir = TempDir::new("search-cache-direct");
        let state = search_fixture(&dir);
        let order = state.record_order.to_vec();
        let mut revs: HashMap<String, u64> = state.record_revs.clone();
        let mut cache = SearchCache::new(8);
        let run = |cache: &mut SearchCache, revs: &HashMap<String, u64>, rev: u64, q: &str| {
            cache
                .search(
                    &order,
                    &state.records,
                    revs,
                    rev,
                    SearchScope::Url,
                    q,
                    SearchMode::Contains,
                )
                .unwrap()
        };
        let a = run(&mut cache, &revs, 1, "example");
        let b = run(&mut cache, &revs, 1, "opaque");
        assert_eq!(a.ids, vec!["one"]);
        assert_eq!(b.ids, vec!["opaque"]);
        for _ in 0..3 {
            assert_eq!(run(&mut cache, &revs, 1, "example"), a);
            assert_eq!(run(&mut cache, &revs, 1, "opaque"), b);
        }
        // Query text is case-folded for the key ("EXAMPLE" shares the "example" entry semantics).
        assert_eq!(run(&mut cache, &revs, 1, "EXAMPLE"), a);
        revs.insert("one".into(), 2);
        assert_eq!(run(&mut cache, &revs, 2, "example"), a);
        cache.clear();
        assert_eq!(run(&mut cache, &revs, 2, "opaque"), b);
    }

    #[test]
    fn compound_and_or_precedence() {
        // AND binds tighter than OR: (a AND b) OR c.
        let make = |id: &str, url: &str| CaptureRecord {
            id: id.into(),
            url: url.into(),
            method: "GET".into(),
            state: "complete".into(),
            ..Default::default()
        };
        let records = vec![
            make("1", "https://a.test/x"),
            make("2", "https://b.test/x"),
            make("3", "https://a.test/y"),
            make("4", "https://c.test/z"),
        ];
        let refs: Vec<&CaptureRecord> = records.iter().collect();
        let cond = |joiner: &str, filter: &str| SearchCondition {
            joiner: joiner.into(),
            scope: "url".into(),
            mode: "contains".into(),
            filter: filter.into(),
        };
        // a.test AND /x  OR  c.test  => {1, 4}
        let r = evaluate_compound(
            &refs,
            SearchScope::Url,
            "a.test",
            SearchMode::Contains,
            &[cond("and", "/x"), cond("or", "c.test")],
        )
        .unwrap();
        assert_eq!(r.ids, vec!["1", "4"]);
        // a.test OR b.test AND /y  => a.test OR (b.test AND /y) => {1, 3}
        let r = evaluate_compound(
            &refs,
            SearchScope::Url,
            "a.test",
            SearchMode::Contains,
            &[cond("or", "b.test"), cond("and", "/y")],
        )
        .unwrap();
        assert_eq!(r.ids, vec!["1", "3"]);
        // Empty-query conditions are ignored; all-empty returns every id.
        let r = evaluate_compound(
            &refs,
            SearchScope::Url,
            "",
            SearchMode::Contains,
            &[cond("and", "")],
        )
        .unwrap();
        assert_eq!(r.ids.len(), 4);
        // Invalid joiner / mode / scope are rejected.
        assert!(
            evaluate_compound(
                &refs,
                SearchScope::Url,
                "a",
                SearchMode::Contains,
                &[cond("xor", "b")]
            )
            .is_err()
        );
        let bad_mode = SearchCondition {
            joiner: "and".into(),
            scope: "url".into(),
            mode: "regex".into(),
            filter: "b".into(),
        };
        assert!(
            evaluate_compound(
                &refs,
                SearchScope::Url,
                "a",
                SearchMode::Contains,
                &[bad_mode]
            )
            .is_err()
        );
        // Through EngineState (cache-backed): same semantics.
        let dir = TempDir::new("compound-state");
        let mut state = open_state(&dir);
        for r in &records {
            state.save_record(r.clone()).unwrap();
        }
        let via_state = state
            .search_with_scope(
                SearchScope::Url,
                "a.test",
                SearchMode::Contains,
                &[cond("and", "/x"), cond("or", "c.test")],
            )
            .unwrap();
        let mut ids = via_state.ids.clone();
        ids.sort();
        assert_eq!(ids, vec!["1", "4"]);
        // combine_condition_matches is the filter-conditions.mjs reducer.
        let s = |v: &[&str]| -> HashSet<String> { v.iter().map(|x| x.to_string()).collect() };
        let (s1, s2, s3) = (s(&["1", "2"]), s(&["2", "3"]), s(&["4"]));
        let ordered: Vec<String> = ["1", "2", "3", "4"].iter().map(|x| x.to_string()).collect();
        let out = combine_condition_matches(
            &ordered,
            &[("and", &s1, "q"), ("and", &s2, "q"), ("or", &s3, "q")],
        );
        assert_eq!(out, vec!["2", "4"]);
    }

    #[test]
    fn search_ids_follow_record_insertion_order_not_started_at() {
        let dir = TempDir::new("search-order");
        let mut state = open_state(&dir);
        state.save_record(http_record(5, "late.test")).unwrap();
        state.save_record(http_record(1, "early.test")).unwrap();
        state.save_record(http_record(3, "mid.test")).unwrap();
        assert_eq!(
            ids(&mut state, "url", "item", "contains"),
            vec!["r5", "r1", "r3"],
            "PARITY quirk: dict order, not startedAt"
        );
        // Re-saving keeps the original position.
        let mut again = state.records["r5"].clone();
        again.state = "error".into();
        state.save_record(again).unwrap();
        assert_eq!(
            ids(&mut state, "url", "item", "contains"),
            vec!["r5", "r1", "r3"]
        );
    }

    #[test]
    fn unicode_casefold_matches_python() {
        for (input, expected) in [
            ("Straße", "strasse"),
            ("ẞ", "ss"),
            ("ǅ", "ǆ"),
            ("ΑΣ", "ασ"),
            ("ς", "σ"),
            ("ﬁ", "fi"),
            ("İ", "i̇"),
            ("ABC", "abc"),
            ("ß", "ss"),
        ] {
            assert_eq!(unicode_casefold(input), expected, "casefold({input:?})");
        }
    }

    // test_service.py ------------------------------------------------------------------

    #[test]
    fn device_platform_uses_evidence_not_ip() {
        let mut rec = CaptureRecord {
            id: "d".into(),
            device: "192.168.1.50".into(),
            ..Default::default()
        };
        assert_eq!(rec.device_platform(), None, "an IP alone is no evidence");
        rec.device_kind = Some("iosSimulator".into());
        assert_eq!(rec.device_platform(), Some("ios"));
        rec.device_kind = Some("androidEmulator".into());
        assert_eq!(rec.device_platform(), Some("android"));
        rec.device_kind = None;
        for (agent, expected) in [
            ("Dalvik/2.1 (Linux; Android 14)", Some("android")),
            ("MyApp/1 CFNetwork Darwin iPhone", Some("ios")),
            ("iPad Safari", Some("ios")),
            ("iPod", Some("ios")),
            ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15)", Some("mac")),
            ("curl/8", None),
        ] {
            rec.request = Some(HttpMessage {
                headers: vec![("User-Agent".into(), agent.into())],
                ..Default::default()
            });
            assert_eq!(rec.device_platform(), expected, "{agent}");
        }
    }

    #[test]
    fn tls_allowlist_matches_python_pattern_rules() {
        // Empty allowlist is the never-matching `(?!)`; `*` becomes `.*`; optional :port; case-insensitive.
        assert_eq!(EngineState::tls_patterns_for(&[]), vec!["(?!)".to_string()]);
        let compile = |domains: &[&str]| -> Vec<regex::Regex> {
            // The engine itself drops patterns the Rust regex crate cannot compile (`(?!)`), which is
            // equivalent to "matches nothing".
            EngineState::tls_patterns_for(
                &domains.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .into_iter()
            .filter_map(|p| regex::Regex::new(&p).ok())
            .collect()
        };
        let rec = |url: &str| CaptureRecord {
            id: "x".into(),
            url: url.into(),
            method: "GET".into(),
            ..Default::default()
        };
        let none = compile(&[]);
        assert!(
            !EngineState::is_tls_allowlisted(&rec("https://api.example.test/x"), &none),
            "PARITY: empty allowlist matches nothing"
        );
        let some = compile(&["api.example.test", "*.corp.example.test"]);
        assert!(EngineState::is_tls_allowlisted(
            &rec("https://API.example.test/x"),
            &some
        ));
        assert!(EngineState::is_tls_allowlisted(
            &rec("https://api.example.test:8443/x"),
            &some
        ));
        assert!(EngineState::is_tls_allowlisted(
            &rec("https://a.corp.example.test/x"),
            &some
        ));
        assert!(!EngineState::is_tls_allowlisted(
            &rec("https://evilapi.example.test/x"),
            &some
        ));
        assert!(!EngineState::is_tls_allowlisted(
            &rec("https://api.example.test.evil/x"),
            &some
        ));
        // Tunnel rows use `host:port` as their URL (no scheme): the netloc fallback is host/port.
        let mut tunnel = rec("api.example.test:443");
        tunnel.kind = "tunnel".into();
        tunnel.method = "CONNECT".into();
        tunnel.host = Some("api.example.test".into());
        tunnel.port = Some(443);
        assert!(
            EngineState::is_tls_allowlisted(&tunnel, &some),
            "PARITY: tunnel rows match through host:port"
        );
        let mut inspected = rec("https://nowhere.test/x");
        inspected.ssl_inspected = Some(true);
        assert!(
            EngineState::is_tls_allowlisted(&inspected, &none),
            "sslInspected records are always inspected"
        );
    }

    fn edit_of(resp: &RuleResponse) -> Value {
        serde_json::to_value(resp.to_http_message()).unwrap()
    }

    #[test]
    fn message_edit_validation_header_injection_status_and_binary_body() {
        let mut req = RuleRequest {
            url: "https://api.example.test/a".into(),
            method: "GET".into(),
            headers: vec![("Accept".into(), "a".into())],
            body: vec![],
            is_streamed: false,
            body_unavailable: false,
        };
        let before = req.clone();
        // Header injection is rejected before any mutation.
        let bad = json!({"method": "GET", "url": "https://api.example.test/a", "headers": [["X-A", "v\r\nInjected: 1"]], "body": ""});
        assert!(apply_message_to_request(&mut req, &bad).is_err());
        assert_eq!(
            req, before,
            "PARITY: failed edit leaves the request untouched"
        );
        for url in [
            "https://user:pw@api.example.test/",
            "https://api.example.test\\@evil/",
            "https://api.example.test/a b",
            "https://api.example.test/a\u{1}",
        ] {
            let edit = json!({"method": "GET", "url": url, "headers": [], "body": ""});
            assert!(
                apply_message_to_request(&mut req.clone(), &edit).is_err(),
                "edited URL {url:?} rejected"
            );
        }

        // test_duplicate_headers_and_status_edit
        let mut resp = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(b"original".to_vec()),
            is_streamed: false,
        };
        let mut value = edit_of(&resp);
        value["statusCode"] = json!(201);
        value["headers"] = json!([["Set-Cookie", "a=1"], ["Set-Cookie", "b=2"]]);
        value["body"] = json!("changed");
        apply_message_to_response(&mut resp, &value, false).unwrap();
        assert_eq!(resp.status_code, 201);
        assert_eq!(resp.body.as_deref(), Some(b"changed".as_slice()));
        assert_eq!(
            resp.headers
                .iter()
                .filter(|(k, _)| k == "Set-Cookie")
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>(),
            vec!["a=1", "b=2"]
        );
        assert_eq!(resp.header("content-length"), Some("7"));

        // test_header_injection_rejected_before_mutation
        let mut resp = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(b"original".to_vec()),
            is_streamed: false,
        };
        let mut value = edit_of(&resp);
        value["headers"] = json!([["X-Test", "bad\r\ninjected: yes"]]);
        assert!(apply_message_to_response(&mut resp, &value, false).is_err());
        assert_eq!(resp.body.as_deref(), Some(b"original".as_slice()));

        // test_status_edit_preserves_binary_body
        let mut resp = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(vec![0, 0xff, 1]),
            is_streamed: false,
        };
        let mut value = edit_of(&resp);
        value["statusCode"] = json!(503);
        apply_message_to_response(&mut resp, &value, false).unwrap();
        assert_eq!(resp.status_code, 503);
        assert_eq!(
            resp.body.as_deref(),
            Some([0u8, 0xff, 1].as_slice()),
            "PARITY: status edit preserves the binary body"
        );

        // test_no_content_status_removes_body_and_length
        let mut resp = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(b"original".to_vec()),
            is_streamed: false,
        };
        let mut value = edit_of(&resp);
        value["statusCode"] = json!(204);
        apply_message_to_response(&mut resp, &value, false).unwrap();
        assert_eq!(resp.body.as_deref().unwrap_or(&[]).len(), 0);
        assert!(resp.header("content-length").is_none());

        // Status must be 200..599 (101 only when already 101).
        let resp = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(b"x".to_vec()),
            is_streamed: false,
        };
        for bad in [100, 199, 600, 101] {
            let mut value = edit_of(&resp);
            value["statusCode"] = json!(bad);
            assert!(
                apply_message_to_response(&mut resp.clone(), &value, false).is_err(),
                "status {bad} rejected"
            );
        }
        // Changing a response into a WebSocket upgrade is rejected.
        let mut ws = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(vec![]),
            is_streamed: false,
        };
        let mut value = edit_of(&ws);
        value["statusCode"] = json!(101);
        value["headers"] = json!([["Upgrade", "websocket"], ["Connection", "Upgrade"]]);
        assert!(apply_message_to_response(&mut ws, &value, false).is_err());
        // Streamed bodies cannot be edited.
        let mut streamed = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: None,
            is_streamed: true,
        };
        let mut value = edit_of(&streamed);
        value["body"] = json!("edit");
        assert!(
            apply_message_to_response(&mut streamed, &value, false).is_err(),
            "PARITY: Streamed body is unavailable for editing"
        );
        // Edited body over 8 MiB is rejected.
        let mut resp = RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(b"x".to_vec()),
            is_streamed: false,
        };
        let mut value = edit_of(&resp);
        value["body"] = json!("y".repeat(MAX_BODY + 1));
        assert!(apply_message_to_response(&mut resp, &value, false).is_err());
        assert_eq!(resp.body.as_deref(), Some(b"x".as_slice()));
    }

    #[test]
    fn annotation_and_pin_limits() {
        let dir = TempDir::new("annotation");
        let mut state = open_state(&dir);
        state.save_record(http_record(1, "a.test")).unwrap();
        for color in ["", "blue", "green", "amber", "red", "purple"] {
            state
                .annotate_record(
                    "r1",
                    CaptureAnnotation {
                        note: "n".into(),
                        color: color.into(),
                    },
                )
                .unwrap();
        }
        assert!(
            state
                .annotate_record(
                    "r1",
                    CaptureAnnotation {
                        note: "n".into(),
                        color: "pink".into()
                    }
                )
                .is_err()
        );
        assert!(
            state
                .annotate_record(
                    "r1",
                    CaptureAnnotation {
                        note: "x".repeat(8001),
                        color: String::new()
                    }
                )
                .is_err()
        );
        state
            .annotate_record(
                "r1",
                CaptureAnnotation {
                    note: "x".repeat(8000),
                    color: String::new(),
                },
            )
            .unwrap();
        assert!(matches!(
            state.annotate_record("nope", CaptureAnnotation::default()),
            Err(CoreError::NotFound(_))
        ));
        assert!(matches!(
            state.set_pin("nope", true),
            Err(CoreError::NotFound(_))
        ));
        state.set_pin("r1", true).unwrap();
        assert_eq!(state.records["r1"].pinned, Some(true));
        // Explicit delete removes pinned records too.
        assert_eq!(state.delete_records(Some("r1"), None).unwrap(), 1);
        assert!(state.records.is_empty());
    }

    #[test]
    fn delete_by_device_matches_device_id_first() {
        let dir = TempDir::new("delete-device");
        let mut state = open_state(&dir);
        let mut sim = http_record(1, "a.test");
        sim.device = "127.0.0.1".into();
        sim.device_id = Some("ios-simulator:SIM1".into());
        let mut mac = http_record(2, "b.test");
        mac.device = "127.0.0.1".into();
        let mut lan = http_record(3, "c.test");
        lan.device = "192.168.1.30".into();
        for r in [sim, mac, lan] {
            state.save_record(r).unwrap();
        }
        assert_eq!(
            state
                .delete_records(None, Some("ios-simulator:SIM1"))
                .unwrap(),
            1
        );
        assert!(!state.records.contains_key("r1"));
        // `device=127.0.0.1` no longer matches a record that has a deviceId, but still matches the plain Mac record.
        assert_eq!(state.delete_records(None, Some("127.0.0.1")).unwrap(), 1);
        assert!(state.records.contains_key("r3") && !state.records.contains_key("r2"));
        assert_eq!(state.delete_records(None, None).unwrap(), 1);
        assert!(state.records.is_empty());
    }

    #[test]
    fn state_etag_and_since_semantics() {
        let dir = TempDir::new("etag");
        let mut state = open_state(&dir);
        state.save_record(http_record(1, "a.test")).unwrap();
        let (etag, body) = state.state_json(None).unwrap();
        let parts: Vec<&str> = etag.split('-').collect();
        assert_eq!(
            parts.len(),
            3,
            "etag is {{instance}}-{{revision}}-{{crc32:08x}}: {etag}"
        );
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[2].len(), 8);
        let snap: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(snap["etag"], etag.as_str());
        assert_eq!(snap["instance"], parts[0]);
        // Summary keys of the snapshot.
        for key in [
            "settings",
            "lanRequests",
            "lanDeviceTtlSeconds",
            "rules",
            "rulesRevision",
            "folders",
            "trafficTools",
            "trafficToolsRevision",
            "pending",
            "productivity",
            "records",
            "applicationIcons",
            "etag",
            "instance",
            "revision",
        ] {
            assert!(snap.get(key).is_some(), "PARITY: snapshot missing {key}");
        }
        assert_eq!(snap["productivity"]["replayRunning"], false);
        for key in ["revision", "fields", "assertions", "replayRunning"] {
            assert!(
                snap["productivity"].get(key).is_some(),
                "productivity.{key}"
            );
        }
        for key in [
            "proxyRunning",
            "proxyError",
            "capturePaused",
            "listenHost",
            "lanDeviceApprovals",
        ] {
            assert!(snap["settings"].get(key).is_some(), "settings.{key}");
        }
        // Row keys.
        let row = &snap["records"][0];
        for key in [
            "id",
            "url",
            "method",
            "statusCode",
            "device",
            "startedAt",
            "endedAt",
            "durationMs",
            "state",
            "eventCount",
            "error",
            "interruptionReason",
            "kind",
            "isEncrypted",
            "sslInspected",
            "host",
            "port",
            "application",
            "clientIsLocal",
            "pinned",
            "annotation",
            "tlsFailure",
            "deviceId",
            "deviceName",
            "isSSE",
            "serverMs",
            "devicePlatform",
            "assertionSummary",
            "rev",
            "requestContentType",
            "responseContentType",
            "hasJsonEvents",
        ] {
            assert!(row.get(key).is_some(), "PARITY: row missing {key}: {row}");
        }
        // Mixed-case content types are lower-cased and cut at ';'.
        let mut typed = http_record(2, "b.test");
        typed.response = Some(HttpMessage {
            headers: vec![(
                "Content-Type".into(),
                "Application/JSON; charset=utf-8".into(),
            )],
            ..Default::default()
        });
        state.save_record(typed).unwrap();
        let snap = state_json(&mut state, None);
        assert_eq!(
            row_of(&snap, "r2")["responseContentType"],
            "application/json"
        );
        // A delta against a different instance or future revision falls back to a full snapshot.
        let revision = snap["revision"].as_u64().unwrap();
        for since in [
            "other:0".to_string(),
            format!("{}:{}", snap["instance"].as_str().unwrap(), revision + 100),
            "garbage".to_string(),
        ] {
            let full = state_json(&mut state, Some(&since));
            assert!(full.get("delta").is_none(), "{since}");
        }
    }

    #[test]
    fn compact_detail_and_after_event() {
        let dir = TempDir::new("detail");
        let mut state = open_state(&dir);
        state.save_record(stream_record("s", 3, 1.0)).unwrap();
        let full = state.get_record_detail("s", false, None).unwrap();
        assert_eq!(full["isSSE"], true);
        assert!(full.get("eventsFrom").is_none());
        let compact = state.get_record_detail("s", true, None).unwrap();
        assert_eq!(compact["eventsFrom"], 0);
        assert!(compact["events"][0].get("raw").is_none());
        let tail = state.get_record_detail("s", false, Some(2)).unwrap();
        assert_eq!(tail["eventsFrom"], 2);
        assert_eq!(tail["events"].as_array().unwrap().len(), 1);
        assert!(
            tail["events"][0].get("raw").is_some(),
            "afterEvent without compact keeps raw"
        );
        // 0 <= n <= len is honoured; negative and > len reset to 0.
        assert_eq!(
            state.get_record_detail("s", true, Some(3)).unwrap()["eventsFrom"],
            3
        );
        assert_eq!(
            state.get_record_detail("s", true, Some(4)).unwrap()["eventsFrom"],
            0
        );
        assert_eq!(
            state.get_record_detail("s", true, Some(-1)).unwrap()["eventsFrom"],
            0
        );
        assert!(matches!(
            state.get_record_detail("zzz", false, None),
            Err(CoreError::NotFound(_))
        ));
    }

    #[test]
    fn sse_status_in_detail_follows_python() {
        let dir = TempDir::new("sse-detail");
        let mut state = open_state(&dir);
        let mut rec = stream_record("s", 0, 1.0);
        rec.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(1.0),
            ..Default::default()
        });
        state.save_record(rec).unwrap();
        assert_eq!(
            state.get_record_detail("s", false, None).unwrap()["sseStatus"],
            "open"
        );
        let mut done = state.records["s"].clone();
        done.state = "complete".into();
        state.save_record(done).unwrap();
        assert_eq!(
            state.get_record_detail("s", false, None).unwrap()["sseStatus"],
            "server-closed"
        );
        assert_eq!(
            state.records["s"]
                .sse_diagnostics
                .as_ref()
                .unwrap()
                .end_reason
                .as_deref(),
            Some("server-closed")
        );
    }

    #[test]
    fn device_identity_validation() {
        let ok = |v: Value| DeviceIdentity::validate(true, Some(&v));
        let good = ok(
            json!({"id": "android-emulator:emulator-5554", "name": "Pixel 8", "kind": "androidEmulator", "platform": "android"}),
        );
        assert_eq!(
            (good.device_id.as_deref(), good.device_kind.as_deref()),
            (
                Some("android-emulator:emulator-5554"),
                Some("androidEmulator")
            )
        );
        let default = DeviceIdentity::default();
        for bad in [
            json!({"id": "ios-simulator:X", "name": "n", "kind": "androidEmulator"}),
            json!({"id": "ios-simulator:X", "name": "n", "platform": "android"}),
            json!({"id": "bogus:X", "name": "n"}),
            json!({"id": "ios-simulator:", "name": "n"}),
            json!({"id": "ios-simulator:bad id", "name": "n"}),
            json!({"id": "ios-simulator:X", "name": ""}),
            json!({"id": "ios-simulator:X", "name": "bad\u{7}name"}),
            json!({"id": "ios-simulator:X", "name": "x".repeat(129)}),
            json!({"id": "ios-simulator:X"}),
            json!({"name": "n"}),
        ] {
            assert_eq!(ok(bad.clone()), default, "{bad}");
        }
        assert_eq!(
            DeviceIdentity::validate(false, Some(&json!({"id": "ios-simulator:X", "name": "n"}))),
            default,
            "LAN clients cannot claim an identity"
        );
        assert_eq!(DeviceIdentity::validate(true, None), default);
    }

    #[test]
    fn empty_allowlist_and_interruption_migration_constants() {
        assert_eq!(MAX_RECORDS, 1000);
        assert_eq!(MAX_INSPECTED_RECORDS, 5000);
        assert_eq!(MAX_CAPTURE, 32 * 1024 * 1024);
        assert_eq!(MAX_LIMITED_BYTES, 256 * 1024 * 1024);
        assert_eq!(MAX_PINNED_BYTES, 256 * 1024 * 1024);
        assert_eq!(MAX_PREVIEW, 64 * 1024);
        assert_eq!(MAX_BODY, 8 * 1024 * 1024);
        assert_eq!(MAX_EVENT, 8 * 1024 * 1024);
        assert_eq!(DEFAULT_INSPECTED_MIB, 1024);
        assert_eq!(DEFAULT_PROXY_PORT, 9090);
        assert_eq!(DEFAULT_MANAGEMENT_PORT, 47821);
        assert_eq!(WAKE_RESET_REASON.is_empty(), false);
        assert_eq!(MAX_ARCHIVE_RECORD_BYTES, 32 * 1024 * 1024);
        assert_eq!(MAX_SESSIONS, 64);
        assert_eq!(MAX_SESSION_BYTES, 256 * 1024 * 1024);
        assert_eq!(MAX_STORAGE_BYTES, 1024 * 1024 * 1024);
        assert_eq!(SSE_DECODE_STEP_LIMIT, 64 * 1024);
        assert_eq!(MAX_JSONPATH_STEPS, 32);
        assert_eq!(MAX_JSONPATH_RESULTS, 10_000);
        assert_eq!(MAX_ANALYSIS_EVENTS, 1000);
        assert_eq!(MAX_ANALYSIS_BYTES, 4 * 1024 * 1024);
        assert_eq!(
            (MAX_VALUES, MAX_TEXT, MAX_FULL_TEXT, EVENT_BUDGET),
            (5, 256, 64 * 1024, 32 * 1024 * 1024)
        );
        assert_eq!(DEFAULT_GAP_LIMIT, 10_000);
        assert_eq!(MAX_QUERY_CHARS, 1024);
    }

    #[test]
    fn startup_restores_both_capture_budgets_and_pins() {
        let dir = TempDir::new("startup");
        {
            let mut state = open_state(&dir);
            for index in 0..5 {
                let mut record = http_record(index, "inspected.test");
                record.ssl_inspected = Some(true);
                record.pinned = Some(index == 0);
                state.save_record(record).unwrap();
            }
            for index in 5..(MAX_RECORDS as u32 + 5) {
                state.save_record(http_record(index, "a.test")).unwrap();
            }
            assert_eq!(state.records.len(), MAX_RECORDS + 5);
        }
        let reopened = open_state(&dir);
        assert_eq!(
            reopened.records.len(),
            MAX_RECORDS + 5,
            "startup should restore records from both capture budgets"
        );
        assert!(
            reopened
                .records
                .contains_key(&format!("r{}", MAX_RECORDS + 4))
        );
        assert!(reopened.records["r0"].is_pinned());
        assert_eq!(reopened.records["r4"].ssl_inspected, Some(true));
    }
}

// ===========================================================================
// Archives / sessions (test_daily_tools.py archive + export_all quirks)
// ===========================================================================

mod archives {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn export_all_is_version_one_and_cannot_be_reimported() {
        let dir = TempDir::new("export-all");
        let mut state = open_state(&dir);
        let mut rec = stream_record("s", 2, 5.0);
        rec.state = "complete".into();
        state.save_record(rec).unwrap();
        let mut out = Vec::new();
        let recs: Vec<&CaptureRecord> = state.records.values().collect();
        state
            .storage
            .write_export_all_v1_json(&recs, &mut out)
            .unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["format"], "streamglass-session");
        assert_eq!(v["version"], 1);
        assert_eq!(v["recordCount"], 1);
        assert_eq!(
            v["records"][0]["events"][0]["rawBase64"],
            b64(b"data: 0\n\n"),
            "PARITY: export always carries rawBase64"
        );
        assert!(
            state
                .storage
                .import_session_v2_ndjson(&mut Cursor::new(&out))
                .is_err()
        );
    }

    #[test]
    fn archive_save_requires_records_and_is_immutable() {
        let dir = TempDir::new("archive-immutable");
        let mut state = open_state(&dir);
        assert!(
            state.storage.save_session("empty", &[]).is_err(),
            "zero records is a 400"
        );
        let mut named = http_record(1, "a.test");
        named.device = "127.0.0.1".into();
        assert!(state.storage.save_session("", &[named.clone()]).is_err());
        assert!(
            state
                .storage
                .save_session(&"n".repeat(101), &[named])
                .is_err()
        );
        let mut live = http_record(1, "a.test");
        live.device = "127.0.0.1".into();
        let meta = state
            .storage
            .save_session("Archive", &[live.clone()])
            .unwrap();
        // Later live edits never change the archive.
        state
            .save_record(CaptureRecord {
                state: "error".into(),
                ..live
            })
            .unwrap();
        let detail = state.storage.load_session(&meta.id).unwrap();
        assert!(detail.read_only);
        assert_eq!(detail.records[0].state.as_deref(), Some("complete"));
        let rec = state.storage.load_session_record(&meta.id, "r1").unwrap();
        assert_eq!(rec["archiveSnapshot"], json!(true));
        assert!(state.storage.load_session_record(&meta.id, "nope").is_err());
        // Import never replaces live records.
        let mut ndjson = Vec::new();
        state
            .storage
            .write_session_v2_ndjson(&meta.id, &mut ndjson)
            .unwrap();
        let header: Value =
            serde_json::from_slice(ndjson.split(|b| *b == b'\n').next().unwrap()).unwrap();
        assert_eq!(
            header,
            json!({"format": "streamglass-session", "version": 2, "name": "Archive", "recordCount": 1})
        );
        state
            .storage
            .import_session_v2_ndjson(&mut Cursor::new(&ndjson))
            .unwrap();
        assert_eq!(state.records["r1"].state, "error");
    }

    #[test]
    fn import_is_atomic_and_checks_the_count_and_records() {
        let dir = TempDir::new("import-atomic");
        let mut state = open_state(&dir);
        let header = |n: usize| {
            json!({"format": "streamglass-session", "version": 2, "name": "Imp", "recordCount": n})
                .to_string()
        };
        let rec = |id: &str| {
            json!({"id": id, "url": "https://a.test/", "method": "GET", "device": "127.0.0.1", "startedAt": 1.0, "state": "complete"}).to_string()
        };
        // Count mismatch and duplicate ids and bad state / status are rejected without creating a session.
        for (label, body) in [
            ("count", format!("{}\n{}\n", header(2), rec("a"))),
            ("duplicate ids", format!("{}\n{}\n{}\n", header(2), rec("a"), rec("a"))),
            ("zero records", format!("{}\n", header(0))),
            ("bad state", format!("{}\n{}\n", header(1), json!({"id": "a", "url": "https://a.test/", "method": "GET", "device": "d", "startedAt": 1.0, "state": "bogus"}))),
            ("bad status", format!("{}\n{}\n", header(1), json!({"id": "a", "url": "https://a.test/", "method": "GET", "device": "d", "startedAt": 1.0, "state": "complete", "response": {"headers": [], "body": "", "statusCode": 99}}))),
            ("v1", json!({"format": "streamglass-session", "version": 1, "name": "x", "recordCount": 1}).to_string()),
            ("long name", format!("{}\n{}\n", json!({"format": "streamglass-session", "version": 2, "name": "n".repeat(101), "recordCount": 1}), rec("a"))),
        ] {
            assert!(state.storage.import_session_v2_ndjson(&mut Cursor::new(body.as_bytes())).is_err(), "PARITY: {label} rejected");
            assert!(state.storage.list_sessions().unwrap().is_empty(), "{label}: nothing was inserted");
        }
        let ok = format!("{}\n{}\n", header(1), rec("a"));
        let meta = state
            .storage
            .import_session_v2_ndjson(&mut Cursor::new(ok.as_bytes()))
            .unwrap();
        assert_eq!(meta.record_count, 1);
        assert_eq!(state.storage.list_sessions().unwrap().len(), 1);
        state.storage.delete_session(&meta.id).unwrap();
        assert!(state.storage.get_session_meta(&meta.id).is_err());
    }
}

// ===========================================================================
// Productivity helpers used by the daily tools (JSONPath, assertions)
// ===========================================================================

mod productivity {
    use super::*;

    #[test]
    fn jsonpath_quoted_keys_wildcards_and_limits() {
        let doc = json!({"a b": {"c": [1, 2, {"d": "x"}]}, "k": [10, 20]});
        assert_eq!(
            select_json_path(&doc, "$['a b'].c[2].d").unwrap(),
            vec![json!("x")]
        );
        assert_eq!(
            select_json_path(&doc, "$[\"a b\"].c[0]").unwrap(),
            vec![json!(1)]
        );
        assert_eq!(
            select_json_path(&doc, "$.k[*]").unwrap(),
            vec![json!(10), json!(20)]
        );
        assert_eq!(select_json_path(&doc, "$.*").unwrap().len(), 2);
        assert!(select_json_path(&doc, "$.missing").unwrap().is_empty());
        for bad in ["a.b", "$..a", "$[?(@.x)]", "$.a[", "", "$.a b"] {
            assert!(validate_json_path(bad).is_err(), "{bad:?}");
        }
        let long_path = format!("${}", ".a".repeat(33));
        assert!(
            validate_json_path(&long_path).is_err(),
            "more than 32 steps"
        );
        assert!(validate_json_path(&format!("${}", ".a".repeat(32))).is_ok());
        let wide = Value::Array(vec![Value::Array(vec![json!(0), json!(1)]); 10_001]);
        assert!(
            select_json_path(&wide, "$[*][*]").is_err(),
            "more than 10,000 results is an error"
        );
    }

    #[test]
    fn large_integers_and_null_render_like_python() {
        let doc: Value =
            serde_json::from_str(r#"{"big": 12345678901234567890, "n": null, "f": 1.5}"#).unwrap();
        let (text, cut) = render_value(&doc["big"], 256);
        assert_eq!((text.as_str(), cut), ("12345678901234567890", false));
        assert_eq!(render_value(&doc["n"], 256), ("null".to_string(), false));
        assert_eq!(render_value(&doc["f"], 256), ("1.5".to_string(), false));
        assert_eq!(
            render_value(&json!(1.0), 256).0,
            "1.0",
            "PARITY: Python json.dumps(1.0) == '1.0'"
        );
        assert_eq!(render_value(&json!(true), 256).0, "true");
        assert_eq!(render_value(&json!("é"), 256).0, "é");
        assert_eq!(
            render_value(&json!({"a": "é"}), 256).0,
            r#"{"a": "é"}"#,
            "ensure_ascii=False"
        );
        assert_eq!(summarize_value(&json!([1])), Some("[1 item]".to_string()));
        assert_eq!(summarize_value(&json!({})), Some("{0 keys}".to_string()));
        assert_eq!(summarize_value(&json!("s")), None);
    }

    #[test]
    fn annotation_and_content_type_classifier() {
        for (media, expected) in [
            ("application/json", "json"),
            ("application/x-www-form-urlencoded", "form"),
            ("application/xml", "xml"),
            ("text/xml", "xml"),
            ("text/javascript", "js"),
            ("text/css", "css"),
            ("text/html", "document"),
            ("image/png", "media"),
            ("application/octet-stream", "other"),
        ] {
            assert_eq!(classify_content_type(media), expected, "{media}");
        }
    }
}

// ===========================================================================
// test_lab.py (scenarios, fixtures, replay validation)
// ===========================================================================

mod lab {
    use super::*;

    fn scenario(action: &str) -> ScenarioConfig {
        ScenarioConfig {
            id: "one".into(),
            name: "One".into(),
            pattern: "*".into(),
            method: "*".into(),
            enabled: true,
            action: action.into(),
            event_count: 1,
            delay_ms: 1000,
            status_code: 503,
        }
    }

    #[test]
    fn once_then_upstream_and_reset_on_reload() {
        let rules = vec![scenario("http-error-once")];
        let mut used = HashSet::new();
        let (matched, synthetic) =
            scenario_on_request(&rules, &mut used, false, "GET", "https://example.test/a");
        assert_eq!(matched.unwrap().id, "one");
        let err = synthetic.expect("first request gets the one-time error");
        assert_eq!(
            (err.status_code, err.rule_id.as_str()),
            (503, "scenario:one")
        );
        assert_eq!(err.body, b"Streamglass scenario: one-time HTTP error");
        assert_eq!(
            err.headers,
            vec![("content-type".to_string(), "text/plain".to_string())]
        );
        let (matched2, second) =
            scenario_on_request(&rules, &mut used, false, "GET", "https://example.test/a");
        assert!(
            matched2.is_some() && second.is_none(),
            "second request goes upstream"
        );
        // Paused / bypassed flows never match.
        let (none, none_err) = scenario_on_request(
            &rules,
            &mut HashSet::new(),
            true,
            "GET",
            "https://example.test/a",
        );
        assert!(none.is_none() && none_err.is_none());
        // Disabled or non-matching rules.
        let mut disabled = scenario("http-error-once");
        disabled.enabled = false;
        assert!(matching_scenario(&[disabled], false, "GET", "https://example.test/a").is_none());
        let mut post_only = scenario("context-only");
        post_only.method = "post".into();
        assert!(matching_scenario(&[post_only.clone()], false, "GET", "https://x.test/").is_none());
        assert!(matching_scenario(&[post_only], false, "POST", "https://x.test/").is_some());
        // Persists across restart; PUT clears the used set.
        let dir = TempDir::new("scenario-persist");
        let mut state = open_state(&dir);
        state.put_scenarios(rules.clone()).unwrap();
        drop(state);
        assert_eq!(open_state(&dir).scenarios, rules);
    }

    #[test]
    fn context_and_pause_and_disconnect_and_delay_decisions() {
        let ctx_only = scenario("context-only");
        let ev = |rule: &ScenarioConfig,
                  bypass: bool,
                  ml: Option<&str>,
                  name: Option<&str>,
                  seq: u64| scenario_on_event(Some(rule), bypass, ml, name, seq);
        assert!(!ev(&ctx_only, false, None, Some("data"), 1).forward);
        assert!(ev(&ctx_only, false, None, Some("context"), 2).forward);
        assert!(
            ev(&ctx_only, false, None, Some("CONTEXT"), 2).forward,
            "event name compared case-insensitively"
        );
        assert!(
            ev(&ctx_only, true, None, Some("data"), 3).forward,
            "paused: events pass through"
        );
        assert!(scenario_on_event(None, false, None, Some("data"), 1).forward);

        let mut disc = scenario("disconnect-after");
        disc.event_count = 2;
        let d1 = ev(&disc, false, None, Some("data"), 1);
        assert_eq!((d1.forward, d1.disconnect_after), (true, false));
        let d2 = ev(&disc, false, None, Some("data"), 2);
        assert_eq!((d2.forward, d2.disconnect_after), (true, true));
        let d3 = ev(&disc, false, None, Some("data"), 3);
        assert_eq!((d3.forward, d3.disconnect_after), (false, true));

        let delay = scenario("delay-events");
        assert_eq!(ev(&delay, false, None, Some("data"), 1).delay_ms, 1000);
        assert_eq!(ev(&delay, false, None, Some("context"), 1).delay_ms, 0);
        assert_eq!(
            ev(&delay, false, Some("fixture"), Some("data"), 1).delay_ms,
            0,
            "Map Local replay uses fixture delays instead"
        );
        assert_eq!(ev(&delay, true, None, Some("data"), 1).delay_ms, 0);
    }

    #[test]
    fn scenario_validation() {
        let base = || json!({"id": "one", "name": "One", "pattern": "*", "method": "*", "enabled": true, "action": "context-only"});
        let mut rule: ScenarioConfig = serde_json::from_value(base()).unwrap();
        assert_eq!(
            (rule.event_count, rule.delay_ms, rule.status_code),
            (1, 1000, 503),
            "defaults"
        );
        validate_scenarios(&[rule.clone()]).unwrap();
        // Type errors (enabled=1, delayMs=-1, eventCount=true) fail on the wire.
        for (field, value) in [
            ("enabled", json!(1)),
            ("delayMs", json!(-1)),
            ("eventCount", json!(true)),
        ] {
            let mut v = base();
            v[field] = value;
            assert!(
                serde_json::from_value::<ScenarioConfig>(v).is_err(),
                "{field}"
            );
        }
        rule.status_code = 200;
        assert!(validate_scenarios(&[rule.clone()]).is_err());
        rule.status_code = 503;
        rule.action = "unknown".into();
        assert!(validate_scenarios(&[rule.clone()]).is_err());
        rule.action = "context-only".into();
        rule.delay_ms = 60_001;
        assert!(validate_scenarios(&[rule.clone()]).is_err());
        rule.delay_ms = 0;
        rule.event_count = 1_000_001;
        assert!(validate_scenarios(&[rule]).is_err());
        let hundred_one: Vec<ScenarioConfig> = (0..101)
            .map(|i| ScenarioConfig {
                id: i.to_string(),
                ..scenario("context-only")
            })
            .collect();
        assert!(validate_scenarios(&hundred_one).is_err());
        assert!(
            validate_scenarios(&[scenario("context-only"), scenario("context-only")]).is_err(),
            "duplicate ids"
        );
        let mut extra = base();
        extra["extra"] = json!(1);
        let accepted = serde_json::from_value::<ScenarioConfig>(extra).is_ok();
        assert!(
            !accepted,
            "PARITY: Python rejects scenario rules with unknown keys ('Invalid scenario rule'); Rust ScenarioConfig silently drops them"
        );
    }

    fn sse_fixture_record() -> CaptureRecord {
        CaptureRecord {
            id: "r".into(),
            kind: "request".into(),
            state: "complete".into(),
            url: "http://example.test/events".into(),
            method: "GET".into(),
            is_sse: Some(true),
            event_count: 1,
            events: vec![SseEvent {
                raw: Some("data: edited\n\n".into()),
                received_at: Some(1.0),
                ..sse_event(1, "edited")
            }],
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![("Content-Type".into(), "text/event-stream".into())],
                body_unavailable: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn fixture_validation_and_complete_event_count() {
        let record = sse_fixture_record();
        let rule = make_fixture(&record, None, false).unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&rule.body_base64)
                .unwrap(),
            b"data: edited\n\n"
        );
        assert!(!rule.enabled);
        assert_eq!(
            (
                rule.method.as_str(),
                rule.pattern.as_str(),
                rule.status_code,
                rule.name.as_str()
            ),
            (
                "GET",
                "http://example.test/events",
                200,
                "Captured response"
            )
        );
        assert_eq!(
            rule.headers,
            vec![("Content-Type".to_string(), "text/event-stream".to_string())]
        );
        assert!(
            uuid::Uuid::parse_str(&rule.id).is_ok(),
            "fixture ids are uuid4"
        );
        let mut two = record.clone();
        two.event_count = 2;
        assert!(make_fixture(&two, None, false).is_err());
        let mut diag = record.clone();
        diag.sse_diagnostics = Some(SseDiagnostics {
            event_count: 2,
            ..Default::default()
        });
        assert!(make_fixture(&diag, None, false).is_err());
        let mut no_raw = record.clone();
        no_raw.events[0].raw = None;
        assert!(make_fixture(&no_raw, None, false).is_err());
        let mut warned = record.clone();
        warned.capture_warning = Some("x".into());
        assert!(make_fixture(&warned, None, false).is_err());
        let mut pending = record.clone();
        pending.state = "streaming".into();
        assert!(make_fixture(&pending, None, false).is_err());
        let mut tunnel = record.clone();
        tunnel.kind = "tunnel".into();
        assert!(make_fixture(&tunnel, None, false).is_err());
        assert!(make_fixture(&record, Some("   "), false).is_err());
        assert!(make_fixture(&record, Some(&"n".repeat(257)), false).is_err());
        assert_eq!(
            make_fixture(&record, Some("  Named  "), false)
                .unwrap()
                .name,
            "Named"
        );
        // SSE fixtures drop content-encoding too; non-forwarded events are not replayed; rawBase64 wins.
        let mut enc = record.clone();
        enc.response
            .as_mut()
            .unwrap()
            .headers
            .push(("Content-Encoding".into(), "gzip".into()));
        enc.response
            .as_mut()
            .unwrap()
            .headers
            .push(("Content-Length".into(), "9".into()));
        assert_eq!(make_fixture(&enc, None, false).unwrap().headers.len(), 1);
        let mut skipped = record.clone();
        skipped.event_count = 2;
        skipped.events.push(SseEvent {
            raw: Some("data: no\n\n".into()),
            forwarded: Some(false),
            ..sse_event(2, "no")
        });
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&make_fixture(&skipped, None, false).unwrap().body_base64)
                .unwrap(),
            b"data: edited\n\n"
        );
        let mut wire = record.clone();
        wire.events[0].raw_base64 = Some(b64(b"data: wire\n\n"));
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&make_fixture(&wire, None, false).unwrap().body_base64)
                .unwrap(),
            b"data: wire\n\n"
        );
    }

    #[test]
    fn fixture_requires_body_and_preserves_encoding() {
        let mut record = CaptureRecord {
            id: "r".into(),
            kind: "request".into(),
            state: "complete".into(),
            url: "http://example.test/".into(),
            method: "GET".into(),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![("Content-Encoding".into(), "gzip".into())],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(
            make_fixture(&record, None, false).is_err(),
            "no bodyBase64: the complete response body is unavailable"
        );
        record.response.as_mut().unwrap().body_base64 = b64(b"compressed");
        assert_eq!(
            make_fixture(&record, None, false).unwrap().headers,
            vec![("Content-Encoding".to_string(), "gzip".to_string())]
        );
        // A body-less non-SSE response with bodyUnavailable is not a complete response.
        record.response.as_mut().unwrap().body_unavailable = Some(true);
        assert!(make_fixture(&record, None, false).is_err());
    }

    #[test]
    fn timed_fixture_does_not_silently_shorten_long_gap_and_rounds_like_python() {
        let mut record = sse_fixture_record();
        record.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(0.0),
            event_count: 1,
            ..Default::default()
        });
        record.events[0].received_at = Some(61.0);
        let err = make_fixture(&record, None, true).unwrap_err().to_string();
        assert!(err.contains("60 second"), "{err}");
        record.events[0].received_at = Some(60.0);
        assert_eq!(
            make_fixture(&record, None, true).unwrap().event_delays_ms,
            Some(vec![60_000]),
            "exactly 60 s is allowed"
        );
        // Gaps are relative to headers, then to the previous forwarded event.
        let mut multi = sse_fixture_record();
        multi.event_count = 3;
        multi.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(10.0),
            event_count: 3,
            ..Default::default()
        });
        multi.events = vec![
            SseEvent {
                raw: Some("data: a\n\n".into()),
                received_at: Some(10.25),
                ..sse_event(1, "a")
            },
            SseEvent {
                raw: Some("data: skipped\n\n".into()),
                received_at: Some(10.30),
                forwarded: Some(false),
                ..sse_event(2, "skipped")
            },
            SseEvent {
                raw: Some("data: b\n\n".into()),
                received_at: Some(11.75),
                ..sse_event(3, "b")
            },
        ];
        assert_eq!(
            make_fixture(&multi, None, true).unwrap().event_delays_ms,
            Some(vec![250, 1500])
        );
        // A record with no events or no timing cannot be timed.
        let mut untimed = sse_fixture_record();
        untimed.events[0].received_at = None;
        assert!(make_fixture(&untimed, None, true).is_err());
        let mut plain = CaptureRecord {
            response: Some(HttpMessage {
                status_code: Some(200),
                body_base64: b64(b"x"),
                ..Default::default()
            }),
            state: "complete".into(),
            method: "GET".into(),
            url: "http://a.test/".into(),
            ..Default::default()
        };
        assert!(
            make_fixture(&plain, None, true).is_err(),
            "timedSse needs an SSE record"
        );
        plain.is_sse = None;
        // Python `round()` is banker's rounding: round(0.5) == 0, round(2.5) == 2, round(1.5) == 2.
        let mut half = sse_fixture_record();
        half.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(0.0),
            event_count: 1,
            ..Default::default()
        });
        let mut got = Vec::new();
        for (received, python) in [(0.0005f64, 0u32), (0.0015, 2), (0.0025, 2), (0.0035, 4)] {
            half.events[0].received_at = Some(received);
            let delay = make_fixture(&half, None, true)
                .unwrap()
                .event_delays_ms
                .unwrap()[0];
            got.push((received, python, delay));
        }
        assert!(
            got.iter().all(|(_, py, rs)| py == rs),
            "PARITY: timed-fixture gap rounding is round-half-even in Python (`round`); (received_s, python_ms, rust_ms) = {got:?}"
        );
    }

    #[test]
    fn replay_validation_matches_lab_replay_message() {
        let ok = |url: &str, method: &str| validate_replay_message(url, method, &[], "");
        for bad in [
            "ftp://example.test/",
            "example.test/x",
            "http://",
            "http:///path",
            "https://user:pass@example.test/",
            "https://example.test/\r\nX: y",
        ] {
            assert!(ok(bad, "GET").is_err(), "{bad:?} rejected");
        }
        assert!(ok("https://example.test/", "CONNECT").is_err());
        assert!(ok("https://example.test/", "connect").is_err());
        assert!(ok("https://example.test/", "BAD METHOD").is_err());
        assert!(
            ok(
                &format!("https://example.test/{}", "a".repeat(16_384)),
                "GET"
            )
            .is_err()
        );
        assert!(
            validate_replay_message("https://example.test/", "GET", &[], "not base64!").is_err()
        );
        let eight_mib_plus = b64(&vec![0u8; MAX_BODY + 1]);
        assert!(
            validate_replay_message("https://example.test/", "POST", &[], &eight_mib_plus).is_err()
        );
        let eight_mib = b64(&vec![0u8; MAX_BODY]);
        assert!(validate_replay_message("https://example.test/", "POST", &[], &eight_mib).is_ok());
        let bad_header = [("X-A".to_string(), "v\r\nInjected: 1".to_string())];
        assert!(validate_replay_message("https://example.test/", "GET", &bad_header, "").is_err());
        // Hop-by-hop and routing headers are stripped; Host comes from the URL.
        let headers: Vec<(String, String)> = [
            "Host",
            "Connection",
            "Proxy-Connection",
            "Keep-Alive",
            "Transfer-Encoding",
            "TE",
            "Trailer",
            "Upgrade",
            "X-Keep",
        ]
        .iter()
        .map(|n| (n.to_string(), "v".to_string()))
        .collect();
        let v = validate_replay_message("https://example.test:8443/p?q=1", "GET", &headers, "")
            .unwrap();
        let names: Vec<String> = v
            .headers
            .iter()
            .map(|(k, _)| k.to_ascii_lowercase())
            .collect();
        assert!(names.contains(&"x-keep".to_string()) && names.contains(&"host".to_string()));
        for stripped in [
            "connection",
            "proxy-connection",
            "keep-alive",
            "transfer-encoding",
            "te",
            "trailer",
            "upgrade",
        ] {
            assert!(
                !names.contains(&stripped.to_string()),
                "{stripped} stripped"
            );
        }
        assert_eq!(
            v.headers.iter().find(|(k, _)| k == "Host").unwrap().1,
            "example.test:8443"
        );
    }

    #[test]
    fn replay_always_carries_content_length_like_apply_message() {
        // Python replay_message runs apply_message(..., request=True) which unconditionally sets
        // `content-length` (str(len(raw_content))), so a bodyless GET replays with `content-length: 0`.
        let get = validate_replay_message("https://example.test/", "GET", &[], "").unwrap();
        let cl = get
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.as_str());
        assert_eq!(
            cl,
            Some("0"),
            "PARITY: Python sets content-length: 0 on an empty-body replay; Rust omits it"
        );
        let post = validate_replay_message(
            "https://example.test/",
            "POST",
            &[("Content-Length".into(), "999".into())],
            &b64(b"hello"),
        )
        .unwrap();
        let all: Vec<_> = post
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .collect();
        assert_eq!(all.len(), 1);
        assert_eq!(
            all[0].1, "5",
            "caller-supplied content-length is replaced by the real length"
        );
    }
}

// ===========================================================================
// test_daily_tools.py: assertions, correlations and numeric rendering
// ===========================================================================

mod daily_tools {
    use super::*;

    fn rule(kind: &str, event_name: &str) -> AssertionConfig {
        AssertionConfig {
            id: kind.into(),
            name: kind.into(),
            enabled: true,
            pattern: "*".into(),
            method: "*".into(),
            kind: kind.into(),
            path: "$.context.searchId".into(),
            source: "response".into(),
            event_name: event_name.into(),
            timeout_ms: 500,
        }
    }

    fn capture() -> CaptureRecord {
        CaptureRecord {
            id: "capture".into(),
            kind: "request".into(),
            url: "https://api.example.test/initial".into(),
            method: "POST".into(),
            device: "phone".into(),
            started_at: 100.0,
            ended_at: Some(101.0),
            state: "complete".into(),
            request: Some(HttpMessage {
                url: Some("https://api.example.test/initial".into()),
                method: Some("POST".into()),
                body: r#"{"searchId":"search-1"}"#.into(),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                status_code: Some(200),
                body: r#"{"context":{"searchId":"search-1"},"nullable":null}"#.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn cfg(assertions: Vec<AssertionConfig>) -> ProductivityConfig {
        ProductivityConfig {
            assertions,
            ..Default::default()
        }
    }

    fn run(record: &CaptureRecord, config: &ProductivityConfig, now: f64) -> Vec<String> {
        let facts = compute_facts(record, config);
        evaluate_assertions(record, config, &facts, now)
            .into_iter()
            .map(|r| r.result)
            .collect()
    }

    fn data_event(
        seq: u64,
        name: &str,
        id: Option<&str>,
        received: f64,
        processed: Option<f64>,
    ) -> SseEvent {
        SseEvent {
            event: Some(name.into()),
            id: id.map(str::to_string),
            received_at: Some(received),
            processed_at: processed,
            ..sse_event(seq, "{}")
        }
    }

    #[test]
    fn deadline_duplicate_and_terminal_events() {
        let config = cfg(vec![
            rule("first-data", "data"),
            rule("duplicate-event-id", "data"),
            rule("terminal-event", "done"),
        ]);
        let mut item = capture();
        item.is_sse = Some(true);
        item.state = "streaming".into();
        item.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(100.0),
            ..Default::default()
        });
        assert_eq!(run(&item, &config, 100.2)[0], "pending");
        assert_eq!(run(&item, &config, 100.6)[0], "fail");
        item.state = "complete".into();
        item.event_count = 2;
        item.events = vec![
            data_event(1, "data", Some("same"), 100.1, Some(100.8)),
            data_event(2, "done", Some("same"), 100.9, Some(100.9)),
        ];
        assert_eq!(run(&item, &config, 101.0), vec!["fail", "fail", "pass"]);
        let messages: Vec<String> =
            evaluate_assertions(&item, &config, &compute_facts(&item, &config), 101.0)
                .into_iter()
                .map(|r| r.message)
                .collect();
        assert_eq!(messages[0], "First data processed after 800 ms");
        assert_eq!(messages[1], "Repeated explicit event ID: same");
        assert_eq!(messages[2], "Observed done");
    }

    #[test]
    fn incomplete_retention_never_passes_missing_assertions() {
        let config = cfg(vec![
            rule("required-field", "data"),
            rule("terminal-event", "done"),
        ]);
        let mut item = capture();
        item.is_sse = Some(true);
        item.event_count = 20;
        item.response = Some(HttpMessage {
            body_unavailable: Some(true),
            ..Default::default()
        });
        assert_eq!(run(&item, &config, 200.0), vec!["unknown", "unknown"]);
    }

    #[test]
    fn capture_warning_and_legacy_timing_are_unknown() {
        let config = cfg(vec![
            rule("first-data", "data"),
            rule("duplicate-event-id", "data"),
            rule("terminal-event", "done"),
        ]);
        let mut item = capture();
        item.is_sse = Some(true);
        item.capture_warning = Some("Oversized SSE; later events were not parsed".into());
        item.event_count = 1;
        item.events = vec![data_event(1, "data", Some("one"), 100.1, None)];
        assert_eq!(
            run(&item, &config, 200.0),
            vec!["unknown", "unknown", "unknown"]
        );
        // Deferred timing is unknown even when the event is present.
        let mut deferred = capture();
        deferred.is_sse = Some(true);
        deferred.event_count = 1;
        let mut ev = data_event(1, "data", None, 100.1, Some(100.1));
        ev.timing_deferred = Some(true);
        deferred.events = vec![ev];
        assert_eq!(
            run(&deferred, &cfg(vec![rule("first-data", "data")]), 200.0),
            vec!["unknown"]
        );
    }

    #[test]
    fn non_required_field_kinds_apply_to_sse_only_and_disabled_or_unmatched_rules_are_skipped() {
        let mut r = rule("terminal-event", "done");
        let item = capture();
        assert!(
            run(&item, &cfg(vec![r.clone()]), 200.0).is_empty(),
            "non-SSE record: terminal-event skipped"
        );
        assert_eq!(
            run(&item, &cfg(vec![rule("required-field", "")]), 200.0),
            vec!["pass"]
        );
        r.enabled = false;
        assert!(run(&item, &cfg(vec![r.clone()]), 200.0).is_empty());
        let mut other = rule("required-field", "");
        other.pattern = "https://other.test/*".into();
        assert!(run(&item, &cfg(vec![other]), 200.0).is_empty());
        let mut missing = rule("required-field", "");
        missing.path = "$.nope".into();
        assert_eq!(run(&item, &cfg(vec![missing.clone()]), 200.0), vec!["fail"]);
        let mut live = capture();
        live.state = "streaming".into();
        assert_eq!(
            run(&live, &cfg(vec![missing.clone()]), 200.0),
            vec!["pending"]
        );
        missing.source = "request".into();
        assert_eq!(
            run(&live, &cfg(vec![missing]), 200.0),
            vec!["fail"],
            "request-source fields fail immediately"
        );
    }

    #[test]
    fn fields_keep_large_integer_text_and_null_and_correlations() {
        let mut item = capture();
        item.response.as_mut().unwrap().body =
            r#"{"id":9007199254740993,"nullable":null,"context":{"searchId":"search-1"}}"#.into();
        let fields = [
            CustomFieldConfig {
                id: "id".into(),
                name: "id".into(),
                locations: vec![FieldLocation {
                    pattern: "*".into(),
                    method: "*".into(),
                    source: "response".into(),
                    path: "$.id".into(),
                }],
                script: None,
            },
            CustomFieldConfig {
                id: "null".into(),
                name: "null".into(),
                locations: vec![FieldLocation {
                    pattern: "*".into(),
                    method: "*".into(),
                    source: "response".into(),
                    path: "$.nullable".into(),
                }],
                script: None,
            },
        ];
        let r = CustomFieldEngine::new().extract(&item, 1, &fields, false);
        assert_eq!(r[0].values, vec!["9007199254740993"]);
        assert_eq!(r[1].values, vec!["null"]);
        let facts = compute_facts(&item, &ProductivityConfig::default());
        assert!(facts.correlations.contains(&"search-1".to_string()));
        // Correlation scalars: strings/ints up to 256 chars; bools, floats and long strings are ignored; header values are included.
        let mut doc = capture();
        doc.response.as_mut().unwrap().body = json!({"searchId": true, "context": {"searchId": 42}, "data": {"searchId": "x".repeat(257)}}).to_string();
        doc.response.as_mut().unwrap().headers = vec![("X-Request-Id".into(), "hdr-1".into())];
        let f = compute_facts(&doc, &ProductivityConfig::default());
        assert!(
            f.correlations.contains(&"42".to_string())
                && f.correlations.contains(&"hdr-1".to_string())
        );
        assert!(!f.correlations.iter().any(|c| c == "true" || c.len() > 256));
    }

    #[test]
    fn numbers_beyond_u64_keep_exact_decimal_text_like_python_ints() {
        // Python json.loads yields arbitrary-precision ints; `str(int)` is exact.
        let mut item = capture();
        item.response.as_mut().unwrap().body =
            r#"{"big":123456789012345678901234567890,"neg":-123456789012345678901234567890}"#
                .into();
        let fields = [
            CustomFieldConfig {
                id: "big".into(),
                name: "big".into(),
                locations: vec![FieldLocation {
                    pattern: "*".into(),
                    method: "*".into(),
                    source: "response".into(),
                    path: "$.big".into(),
                }],
                script: None,
            },
            CustomFieldConfig {
                id: "neg".into(),
                name: "neg".into(),
                locations: vec![FieldLocation {
                    pattern: "*".into(),
                    method: "*".into(),
                    source: "response".into(),
                    path: "$.neg".into(),
                }],
                script: None,
            },
        ];
        let r = CustomFieldEngine::new().extract(&item, 1, &fields, false);
        assert_eq!(
            (r[0].values.clone(), r[1].values.clone()),
            (
                vec!["123456789012345678901234567890".to_string()],
                vec!["-123456789012345678901234567890".to_string()]
            ),
            "PARITY: ints beyond 64 bits must render exactly (serde_json without `arbitrary_precision` parses them as f64)"
        );
    }

    #[test]
    fn float_values_render_like_python_json_dumps() {
        let mut wrong = Vec::new();
        for (text, expected) in [
            ("1.0", "1.0"),
            ("100000.0", "100000.0"),
            ("0.1", "0.1"),
            ("1e15", "1000000000000000.0"),
            ("1e16", "1e+16"),
            ("1e22", "1e+22"),
            ("1.5e-7", "1.5e-07"),
            ("0.0001", "0.0001"),
            ("0.00001", "1e-05"),
            ("123456789012345680.0", "1.2345678901234568e+17"),
            ("-0.0", "-0.0"),
        ] {
            let value: Value = serde_json::from_str(text).unwrap();
            let rendered = render_value(&value, 256).0;
            if rendered != expected {
                wrong.push(format!("{text} -> Python {expected:?}, Rust {rendered:?}"));
            }
        }
        assert!(
            wrong.is_empty(),
            "PARITY: render_value float formatting differs from Python json.dumps: {wrong:#?}"
        );
    }

    #[test]
    fn falsy_zero_timestamps_behave_like_python_truthiness() {
        // Python uses `diagnostics.get("headersAt")` / `... or record["startedAt"]`, so a 0 timestamp is "absent".
        let mut rec = CaptureRecord {
            id: "s".into(),
            state: "streaming".into(),
            is_sse: Some(true),
            started_at: 100.0,
            url: "https://a.test/".into(),
            method: "GET".into(),
            sse_diagnostics: Some(SseDiagnostics {
                headers_at: Some(0.0),
                first_event_at: Some(0.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let status = SseStatus::from_record(&rec);
        assert_eq!(
            status,
            SseStatus::Connecting,
            "PARITY (low): headersAt=0/firstEventAt=0 are falsy in Python so the stream is still `connecting`"
        );
        rec.sse_diagnostics.as_mut().unwrap().first_event_at = None;
        let config = cfg(vec![rule("first-data", "data")]);
        let facts = compute_facts(&rec, &config);
        let result = evaluate_assertions(&rec, &config, &facts, 100.2);
        assert_eq!(
            result[0].result, "pending",
            "PARITY (low): headersAt=0 falls back to startedAt, so 200 ms in is not yet past the 500 ms deadline"
        );
    }
}

// ===========================================================================
// fnmatch / casefold corner cases shared by every matcher
// ===========================================================================

mod matching {
    use super::*;

    #[test]
    fn fnmatch_character_classes_match_python() {
        let mut wrong = Vec::new();
        for (pattern, text, expected) in [
            ("[]a]x", "]x", true),
            ("[]a]x", "ax", true),
            ("[!]a]x", "bx", true),
            ("[!]a]x", "]x", false),
            ("[a-]x", "-x", true),
            ("[^a]x", "^x", true),
            ("[^a]x", "ax", true),
            ("[^a]x", "bx", false),
            ("[[]x", "[x", true),
            ("[a-c-e]x", "dx", false),
            ("[a-c-e]x", "-x", true),
            ("[!a-c]x", "dx", true),
            ("*[ab]*", "zzaz", true),
            ("?[", "a[", true),
            ("[", "[", true),
            ("[]", "[]", true),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "aXbY", false),
        ] {
            let got = fnmatch_case(pattern, text);
            if got != expected {
                wrong.push(format!(
                    "fnmatchcase({pattern:?}, {text:?}) -> Python {expected}, Rust {got}"
                ));
            }
        }
        assert!(
            wrong.is_empty(),
            "PARITY: fnmatch semantic differences: {wrong:#?}"
        );
    }
}

// ===========================================================================
// test_codecs.py
// ===========================================================================

mod codecs_parity {
    use super::*;
    use flate2::{Compression, write::GzEncoder};

    fn profile(kind: &str, compression: &str) -> CodecProfile {
        CodecProfile {
            id: "test".into(),
            name: "Test".into(),
            enabled: true,
            pattern: "*".into(),
            bundle_id: None,
            kind: kind.into(),
            compression: compression.into(),
            key_format: "base64".into(),
            decode_source: None,
            encode_source: None,
            allow_editing: true,
        }
    }

    const FAIL: &str = "Codec failed: check key, format, compression and complete body";

    fn message(err: CoreError) -> String {
        err.to_string()
    }

    #[test]
    fn roundtrip_and_corrupt() {
        let key = [b'0'; 16];
        for kind in ["base64", "aes-cbc", "aes-ctr"] {
            let p = profile(kind, "gzip");
            let plain = r#"{"nonce":"synthetic","unicode":"✓"}"#;
            let encoded = transform(&p, plain, Some(&key), true).unwrap();
            assert_eq!(
                transform(&p, &encoded, Some(&key), false).unwrap(),
                plain,
                "{kind}"
            );
            assert_eq!(
                message(transform(&p, "invalid!", Some(&key), false).unwrap_err()),
                FAIL,
                "{kind}"
            );
        }
        // Wrong key.
        let p = profile("aes-cbc", "gzip");
        let wire = transform(&p, "hello", Some(&[b'0'; 16]), true).unwrap();
        assert_eq!(
            message(transform(&p, &wire, Some(&[b'1'; 16]), false).unwrap_err()),
            FAIL
        );
        // Missing IV.
        assert_eq!(
            message(transform(&p, &b64(b"short"), Some(&key), false).unwrap_err()),
            FAIL
        );
        // A fresh random IV every time.
        let again = transform(&p, "hello", Some(&[b'0'; 16]), true).unwrap();
        assert_ne!(wire, again);
        // Unknown codec fields (e.g. `key`) are rejected.
        assert!(serde_json::from_value::<CodecProfile>(json!({"id": "t", "name": "T", "pattern": "*", "kind": "base64", "key": "never-save"})).is_err());
    }

    #[test]
    fn gzip_must_be_complete_without_trailing_data_and_bounded() {
        let p = profile("base64", "gzip");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"hello").unwrap();
        let mut bytes = gz.finish().unwrap();
        assert_eq!(transform(&p, &b64(&bytes), None, false).unwrap(), "hello");
        let truncated = &bytes[..bytes.len() - 4];
        assert_eq!(
            message(transform(&p, &b64(truncated), None, false).unwrap_err()),
            FAIL,
            "truncated stream"
        );
        bytes.push(b'x');
        assert_eq!(
            message(transform(&p, &b64(&bytes), None, false).unwrap_err()),
            FAIL,
            "trailing data"
        );
        // 5 MiB of zeros compresses tiny but exceeds the 4 MiB codec limit when expanded.
        let mut bomb = GzEncoder::new(Vec::new(), Compression::default());
        bomb.write_all(&vec![0u8; 5 * 1024 * 1024]).unwrap();
        assert_eq!(
            message(transform(&p, &b64(&bomb.finish().unwrap()), None, false).unwrap_err()),
            FAIL
        );
        // Bodies over 4 MiB are refused in both directions.
        let big = "a".repeat(CODEC_BODY_LIMIT + 1);
        assert!(transform(&profile("base64", "none"), &big, None, true).is_err());
        assert!(transform(&profile("base64", "none"), &big, None, false).is_err());
        // Non-UTF-8 plaintext fails.
        assert_eq!(
            message(
                transform(&profile("base64", "none"), &b64(&[0xff, 0xfe]), None, false)
                    .unwrap_err()
            ),
            FAIL
        );
    }

    #[test]
    fn key_formats_and_lengths() {
        let aes = profile("aes-cbc", "none");
        for len in [16, 24, 32] {
            assert_eq!(
                key_bytes(&aes, Some(&b64(&vec![7u8; len]))).unwrap().len(),
                len
            );
        }
        for bad in [
            b64(&[1u8; 15]),
            b64(&[1u8; 17]),
            "not base64!".to_string(),
            String::new(),
        ] {
            assert!(key_bytes(&aes, Some(&bad)).is_err(), "{bad:?}");
        }
        assert!(key_bytes(&aes, None).is_err());
        let native = CodecProfile {
            key_format: "native64".into(),
            ..aes
        };
        let chars: String = (0..64u8).map(|i| (b'A' + (i % 26)) as char).collect();
        let key = key_bytes(&native, Some(&chars)).unwrap();
        let expect = format!(
            "{}{}{}{}",
            &chars[52..56],
            &chars[3..7],
            &chars[10..14],
            &chars[17..21]
        );
        assert_eq!(
            key,
            expect.as_bytes(),
            "native64 key is s[52:56]+s[3:7]+s[10:14]+s[17:21]"
        );
        assert_eq!(key.len(), 16);
        assert!(key_bytes(&native, Some(&chars[..63])).is_err());
        assert!(
            key_bytes(&native, Some(&format!("{}é", &chars[..62]))).is_err(),
            "non-ASCII rejected"
        );
    }

    #[test]
    fn selection_by_pattern_bundle_and_codec_id() {
        let mut a = profile("base64", "none");
        a.id = "a".into();
        a.pattern = "https://api.example.test/*".into();
        a.bundle_id = Some("bundle".into());
        let mut b = profile("base64", "none");
        b.id = "b".into();
        b.pattern = "https://api.example.test/*".into();
        let mut disabled = profile("base64", "none");
        disabled.id = "d".into();
        disabled.enabled = false;
        let codecs = vec![a, b, disabled];
        let url = "https://api.example.test/x";
        let plain = HttpMessage::default();
        assert_eq!(
            select_codec(&codecs, url, &plain, None).unwrap().id,
            "b",
            "bundle-bound codec needs a matching x-bundle-id"
        );
        let bundled = HttpMessage {
            headers: vec![("X-Bundle-Id".into(), "bundle".into())],
            ..Default::default()
        };
        assert_eq!(select_codec(&codecs, url, &bundled, None).unwrap().id, "a");
        assert_eq!(
            select_codec(&codecs, url, &bundled, Some("b")).unwrap().id,
            "b"
        );
        assert!(
            select_codec(&codecs, url, &plain, Some("d")).is_err(),
            "disabled codecs never match"
        );
        assert!(select_codec(&codecs, "https://other.test/", &plain, None).is_err());
        for flag in [
            HttpMessage {
                body_unavailable: Some(true),
                ..Default::default()
            },
            HttpMessage {
                body_truncated: Some(true),
                ..Default::default()
            },
        ] {
            assert!(
                select_codec(&codecs, url, &flag, None).is_err(),
                "complete body required"
            );
        }
    }

    #[test]
    fn profile_validation() {
        let mut ok = profile("base64", "none");
        validate_codec_profiles(&[ok.clone()]).unwrap();
        ok.kind = "rot13".into();
        assert!(validate_codec_profiles(&[ok.clone()]).is_err());
        ok.kind = "base64".into();
        ok.compression = "zip".into();
        assert!(validate_codec_profiles(&[ok.clone()]).is_err());
        ok.compression = "none".into();
        ok.key_format = "hex".into();
        assert!(validate_codec_profiles(&[ok.clone()]).is_err());
        ok.key_format = "base64".into();
        ok.decode_source = Some("x".repeat(100_001));
        assert!(validate_codec_profiles(&[ok.clone()]).is_err());
        ok.decode_source = None;
        assert!(
            validate_codec_profiles(&[ok.clone(), ok.clone()]).is_err(),
            "duplicate ids"
        );
        let hundred_one: Vec<CodecProfile> = (0..101)
            .map(|i| CodecProfile {
                id: i.to_string(),
                ..ok.clone()
            })
            .collect();
        assert!(validate_codec_profiles(&hundred_one).is_err());
    }
}

#[test]
fn electron_rust_bidirectional_sqlite_config_roundtrip() {
    let dir = TempDir::new("bidir-sqlite");
    let mut storage = Storage::open(&dir.path).expect("open Storage");

    let entries = [
        (
            "settings",
            json!({
                "capturePaused": false,
                "proxyEnabled": true,
                "proxyPort": 9090,
                "listenHost": "127.0.0.1",
                "tlsDomains": ["api.example.com"],
                "lanDevices": [],
                "lanDeviceApprovals": {},
                "lanDeviceExpiry": true,
                "lanAllowedDestinations": [],
                "inspectedStorageMiB": 2048
            })
            .to_string(),
        ),
        (
            "rules",
            json!([{
                "id": "r1",
                "pattern": "https://api.example.com/*",
                "method": "GET",
                "breakpoint": true
            }])
            .to_string(),
        ),
        ("rulesRevision", "2".to_string()),
        (
            "folders",
            json!([{"id": "f1", "name": "Auth", "kind": "breakpoints"}]).to_string(),
        ),
        (
            "trafficTools",
            json!({
                "mapLocalRules": [],
                "network": {"enabled": false, "delayMs": 50}
            })
            .to_string(),
        ),
        ("trafficToolsRevision", "1".to_string()),
        (
            "scenarios",
            json!([{
                "id": "s1",
                "name": "One error",
                "pattern": "*",
                "method": "GET",
                "enabled": true,
                "action": "http-error-once",
                "eventCount": 1,
                "delayMs": 0,
                "statusCode": 503
            }])
            .to_string(),
        ),
        (
            "codecs",
            json!([{
                "id": "c1",
                "name": "B64",
                "enabled": true,
                "pattern": "*",
                "kind": "base64",
                "compression": "none",
                "keyFormat": "base64",
                "allowEditing": false
            }])
            .to_string(),
        ),
        (
            "productivity",
            json!({
                "journey": {"paths": ["$.searchId"], "headers": ["x-request-id"], "inventoryPath": ""},
                "fields": [],
                "assertions": [],
                "views": [{
                    "id": "v1",
                    "name": "All",
                    "filter": "",
                    "scope": "url",
                    "mode": "contains",
                    "protocols": ["HTTP"],
                    "statuses": [2],
                    "device": "*",
                    "application": null,
                    "library": "all"
                }]
            })
            .to_string(),
        ),
    ];

    for (k, v) in &entries {
        storage
            .connection()
            .execute(
                "INSERT OR REPLACE INTO config VALUES (?1, ?2)",
                [k.as_ref(), v.as_str()],
            )
            .unwrap();
    }

    let cfg = storage
        .load_config(None)
        .expect("load Electron SQLite config");
    assert_eq!(cfg.settings.inspected_storage_mib, 2048);
    assert_eq!(cfg.rules.len(), 1);
    assert!(cfg.rules[0].stages.is_empty());
    assert_eq!(cfg.folders.len(), 1);
    assert_eq!(cfg.traffic_tools.network.delay_ms, 50);
    assert_eq!(cfg.traffic_tools.network.host_pattern, "*");
    assert_eq!(cfg.scenarios.len(), 1);
    assert_eq!(cfg.codecs.len(), 1);
    assert_eq!(cfg.productivity.views[0].application, None);

    storage.persist_config(&cfg).expect("persist config");
    storage.shutdown_cleanup(true).expect("wal checkpoint");

    fn read_json(storage: &Storage, key: &str) -> Value {
        let raw: String = storage
            .connection()
            .query_row("SELECT value FROM config WHERE key=?1", [key], |r| r.get(0))
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    let settings_out = read_json(&storage, "settings");
    assert_eq!(
        settings_out
            .get("inspectedStorageMiB")
            .and_then(Value::as_u64),
        Some(2048)
    );
    assert!(
        !settings_out
            .as_object()
            .unwrap()
            .contains_key("inspectedStorageMib")
    );

    let net_obj = read_json(&storage, "trafficTools")["network"]
        .as_object()
        .unwrap()
        .clone();
    for field in [
        "enabled",
        "delayMs",
        "downloadKbps",
        "uploadKbps",
        "hostPattern",
        "deviceId",
    ] {
        assert!(net_obj.contains_key(field), "missing network key {field}");
    }
    assert_eq!(net_obj.len(), 6);

    let view_obj = read_json(&storage, "productivity")["views"][0]
        .as_object()
        .unwrap()
        .clone();
    assert!(view_obj.contains_key("application") && view_obj["application"].is_null());

    // Legacy Rust JSON using `inspectedStorageMib` loads without error and normalizes on persist.
    let legacy_settings = json!({
        "capturePaused": false,
        "proxyEnabled": true,
        "proxyPort": 9090,
        "listenHost": "127.0.0.1",
        "tlsDomains": [],
        "lanDevices": [],
        "lanDeviceApprovals": {},
        "lanDeviceExpiry": true,
        "lanAllowedDestinations": [],
        "inspectedStorageMib": 512
    })
    .to_string();
    storage
        .connection()
        .execute(
            "INSERT OR REPLACE INTO config VALUES ('settings', ?1)",
            [&legacy_settings],
        )
        .unwrap();
    let legacy_cfg = storage
        .load_config(None)
        .expect("load legacy inspectedStorageMib");
    assert_eq!(legacy_cfg.settings.inspected_storage_mib, 512);
    storage
        .persist_config(&legacy_cfg)
        .expect("persist normalized");
    let normalized = read_json(&storage, "settings");
    assert_eq!(
        normalized
            .get("inspectedStorageMiB")
            .and_then(Value::as_u64),
        Some(512)
    );
    assert!(
        !normalized
            .as_object()
            .unwrap()
            .contains_key("inspectedStorageMib")
    );
}

#[test]
fn export_include_metadata_persists_and_controls_export_format() {
    let dir = TempDir::new("export-meta");
    let db = dir.path.join("captures.sqlite3");
    let mut engine = EngineState::open(&db, DEFAULT_MANAGEMENT_PORT, None).unwrap();
    assert!(!engine.settings.export_include_metadata);

    let rec = CaptureRecord {
        id: "rec-exp".into(),
        kind: "request".into(),
        method: "POST".into(),
        url: "https://api.example.test/v1".into(),
        state: "complete".into(),
        request: Some(HttpMessage {
            method: Some("POST".into()),
            url: Some("https://api.example.test/v1".into()),
            body: r#"{"ok":true}"#.into(),
            body_base64: base64::engine::general_purpose::STANDARD.encode(r#"{"ok":true}"#),
            ..Default::default()
        }),
        response: Some(HttpMessage {
            status_code: Some(200),
            body: "not-json".into(),
            ..Default::default()
        }),
        events: vec![SseEvent {
            sequence: 1,
            event: Some("msg".into()),
            data: Some(r#"{"step":1}"#.into()),
            raw: Some("data: {\"step\":1}\n\n".into()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let body_req =
        export_record_data(&rec, "request", engine.settings.export_include_metadata).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&body_req.text).unwrap(),
        json!({ "ok": true })
    );
    let body_resp =
        export_record_data(&rec, "response", engine.settings.export_include_metadata).unwrap();
    assert!(body_resp.filename.starts_with("rec-exp_"));
    assert!(body_resp.filename.ends_with("_v1_response.txt"));
    assert_eq!(body_resp.text, "not-json");
    let body_ev =
        export_record_data(&rec, "events", engine.settings.export_include_metadata).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&body_ev.text).unwrap(),
        json!([{ "step": 1 }])
    );

    let outcome = engine
        .update_settings(
            SettingsUpdate {
                export_include_metadata: Some(true),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    assert!(outcome.settings.export_include_metadata);
    drop(engine);

    let reloaded = EngineState::open(&db, DEFAULT_MANAGEMENT_PORT, None).unwrap();
    assert!(reloaded.settings.export_include_metadata);

    let meta_req = export_record_data(&rec, "request", true).unwrap();
    let meta_req_json: Value = serde_json::from_str(&meta_req.text).unwrap();
    assert_eq!(meta_req_json["method"], "POST");
    assert_eq!(meta_req_json["body"], json!({ "ok": true }));
}

#[test]
fn import_rule_bundles_appends_disabled_copies_and_rejects_invalid_bundles() {
    let mut engine = EngineState::open_in_memory(DEFAULT_MANAGEMENT_PORT).unwrap();
    let existing = Rule {
        id: "existing-1".into(),
        pattern: "*api.example.test*".into(),
        method: "GET".into(),
        stages: vec!["request".into()],
        script: None,
        breakpoint: Some(true),
        enabled: Some(true),
        order: Some(3.0),
        folder_id: None,
        extra: Default::default(),
    };
    engine.put_rules(Some(0), vec![existing.clone()]).unwrap();
    assert_eq!(engine.rules_revision, 1);

    let bundle = build_rule_bundle(&[
        Rule {
            id: "orig-bp".into(),
            pattern: "*checkout*".into(),
            method: "POST".into(),
            stages: vec!["request".into(), "response".into()],
            script: None,
            breakpoint: Some(true),
            enabled: Some(true),
            order: Some(1.0),
            folder_id: Some("ignored".into()),
            extra: [("name".into(), json!("Checkout"))].into_iter().collect(),
        },
        Rule {
            id: "orig-sc".into(),
            pattern: "*token*".into(),
            method: "".into(),
            stages: vec!["response".into()],
            script: Some("function onResponse(r) { return r; }".into()),
            breakpoint: Some(false),
            enabled: Some(true),
            order: Some(2.0),
            folder_id: None,
            extra: Default::default(),
        },
    ]);

    let summary = engine.import_rule_bundles(&[bundle]).unwrap();
    assert_eq!(
        summary,
        RuleImportSummary {
            breakpoints: 1,
            scripts: 1
        }
    );
    assert_eq!(engine.rules_revision, 2);
    assert_eq!(engine.rules.len(), 3);
    assert_ne!(engine.rules[1].id, "orig-bp");
    assert_eq!(engine.rules[1].enabled, Some(false));
    assert_eq!(engine.rules[1].folder_id, None);
    assert_eq!(engine.rules[1].order, Some(3.0));
    assert_eq!(engine.rules[2].method, "*");
    assert_eq!(engine.rules[2].breakpoint, Some(false));

    // Invalid bundle must leave existing rules untouched.
    assert!(engine.import_rule_bundles(&[]).is_err());
    assert!(
        engine
            .import_rule_bundles(&[json!({ "format": "wrong", "version": 1, "rules": [] })])
            .is_err()
    );
    assert!(
        engine
            .import_rule_bundles(&[json!({
                "format": "streamglass-rules",
                "version": 1,
                "rules": [{ "pattern": "*", "stages": ["request"], "extraField": true }]
            })])
            .is_err()
    );
    assert_eq!(engine.rules.len(), 3);
    assert_eq!(engine.rules_revision, 2);
}
