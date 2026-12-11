//! Core unit and integration tests for `streamglass-core` engine state, storage, LAN guard,
//! security, large-body streaming previews, rules, codecs, custom fields, and fixtures.

use std::collections::HashMap;
use std::io::Cursor;
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::{Value, json};
use streamglass_core::{
    ApplicationInfo, AssertionConfig, CaptureAnnotation, CaptureRecord, CodecProfile, CoreError,
    CustomFieldConfig, CustomFieldScriptRequest, CustomFieldScriptRunner, DEVICE_REFUSED,
    DEVICE_TTL_SECONDS, DeviceIdentity, EngineState, FieldLocation, FolderMutation, HttpMessage,
    JourneyGroup, LARGE_BODY_PREVIEW_LIMIT, LARGE_BODY_WARNING, LanDestinationPolicy, LanGuard,
    LargeBodyDecision, MAX_BODY, MAX_BUFFERED_BODY, MAX_INSPECTED_RECORDS, MAX_LIMITED_BYTES,
    MAX_PREVIEW, ProductivityConfig, RetentionLimits, Rule, Settings, SettingsUpdate, SseEvent,
    StreamPreviewAccumulator, build_message_value, canonical_python_json,
    decide_response_buffering, decode_preview, is_restricted_addr, redirect_gate_approval,
    sign_approval_stamp, validate_destinations, validate_host, validate_origin,
    validate_streamed_header_edit, verify_approval_stamp, verify_bearer_token,
};

#[test]
fn stale_response_save_keeps_resolved_simulator_attribution() {
    let dir = TempDir::new("simulator-attribution");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open state");
    let mut response = make_record("capture", "https://example.test/", 100.0, 0);
    let mut attributed = response.clone();
    attributed.state = "pending".into();
    attributed.client_is_local = Some(true);
    attributed.device_id = Some("ios-simulator:example".into());
    attributed.device_name = Some("Example Simulator".into());
    attributed.device_kind = Some("iosSimulator".into());
    state
        .save_record(attributed)
        .expect("save attributed capture");

    response.status_code = Some(200);
    state
        .save_record(response)
        .expect("save completed response");

    let saved = &state.records["capture"];
    assert_eq!(saved.state, "complete");
    assert_eq!(saved.status_code, Some(200));
    assert_eq!(saved.client_is_local, Some(true));
    assert_eq!(saved.device_id.as_deref(), Some("ios-simulator:example"));
    assert_eq!(saved.device_name.as_deref(), Some("Example Simulator"));
    assert_eq!(saved.device_kind.as_deref(), Some("iosSimulator"));
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-core-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_record(id: &str, url: &str, started_at: f64, events: usize) -> CaptureRecord {
    let sse_events: Vec<SseEvent> = (0..events)
        .map(|n| SseEvent {
            event: Some("message".to_string()),
            data: Some(format!(r#"{{"n":{n}}}"#)),
            raw: Some(format!("data: {{\"n\":{n}}}\n\n")),
            dispatch: Some(true),
            sequence: (n + 1) as u64,
            received_at: Some(started_at + n as f64 * 0.1),
            forwarded: Some(true),
            ..Default::default()
        })
        .collect();

    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        url: url.to_string(),
        method: "GET".to_string(),
        device: "127.0.0.1".to_string(),
        started_at,
        state: "complete".to_string(),
        event_count: events as u64,
        events: sse_events,
        request: Some(HttpMessage {
            url: Some(url.to_string()),
            method: Some("GET".to_string()),
            headers: vec![("User-Agent".to_string(), "Test/1.0".to_string())],
            body: String::new(),
            body_base64: String::new(),
            size: Some(0),
            encoded_size: Some(0),
            ..Default::default()
        }),
        response: Some(HttpMessage {
            status_code: Some(200),
            headers: vec![(
                "content-type".to_string(),
                if events > 0 {
                    "text/event-stream".to_string()
                } else {
                    "application/json".to_string()
                },
            )],
            body: if events > 0 {
                String::new()
            } else {
                "{}".to_string()
            },
            body_base64: if events > 0 {
                String::new()
            } else {
                "e30=".to_string()
            },
            size: Some(if events > 0 { 0 } else { 2 }),
            encoded_size: Some(if events > 0 { 0 } else { 2 }),
            ..Default::default()
        }),
        is_sse: if events > 0 { Some(true) } else { None },
        ..Default::default()
    }
}

#[test]
fn storage_wal_round_trip_and_sse_append_rewrite() {
    let dir = TempDir::new("wal");
    {
        let mut state = EngineState::open(&dir.path, 47821, None).expect("open state");
        let mode: String = state
            .storage
            .connection()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("pragma");
        assert_eq!(mode.to_ascii_lowercase(), "wal");

        let mut rec = make_record("stream-1", "https://api.example.test/sse", 100.0, 2);
        state.save_record(rec.clone()).expect("save 2 events");
        let ev_count: i64 = state
            .storage
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM events WHERE record='stream-1'",
                [],
                |r| r.get(0),
            )
            .expect("count events");
        assert_eq!(ev_count, 2);

        rec.events.push(SseEvent {
            event: Some("done".to_string()),
            data: Some("[DONE]".to_string()),
            raw: Some("event: done\ndata: [DONE]\n\n".to_string()),
            dispatch: Some(true),
            sequence: 3,
            received_at: Some(100.3),
            forwarded: Some(true),
            ..Default::default()
        });
        rec.event_count = 3;
        state.save_record(rec.clone()).expect("append 3rd event");
        let payload: String = state
            .storage
            .connection()
            .query_row("SELECT payload FROM records WHERE id='stream-1'", [], |r| {
                r.get(0)
            })
            .expect("read payload");
        assert!(
            payload.contains(r#""events":[]"#),
            "stored payload must omit events"
        );

        rec.events.truncate(1);
        rec.event_count = 1;
        state.save_record(rec).expect("truncate to 1 event");
    }

    let reopened = EngineState::open(&dir.path, 47821, None).expect("reopen");
    let rec = reopened.records.get("stream-1").expect("record reloaded");
    assert_eq!(rec.events.len(), 1);
    assert_eq!(rec.events[0].sequence, 1);
    assert!(
        reopened.record_sizes["stream-1"] > 0,
        "record size should be tracked"
    );
}

#[test]
fn pin_survives_eviction_and_restart_and_startup_clearing() {
    let dir = TempDir::new("pin-eviction");
    {
        let mut state = EngineState::open(&dir.path, 47821, None).expect("open");
        state.set_retention_limits(RetentionLimits {
            limited_records: 2,
            limited_bytes: MAX_LIMITED_BYTES,
            inspected_records: MAX_INSPECTED_RECORDS,
        });
        let mut pinned = make_record("r0", "https://example.test/0", 1.0, 0);
        pinned.pinned = Some(true);
        state.save_record(pinned).expect("save pinned");
        for i in 1..4 {
            state
                .save_record(make_record(
                    &format!("r{i}"),
                    &format!("https://example.test/{i}"),
                    (i + 1) as f64,
                    0,
                ))
                .expect("save unpinned");
        }
        let keys: Vec<&str> = {
            let mut k: Vec<&str> = state.records.keys().map(String::as_str).collect();
            k.sort();
            k
        };
        assert_eq!(keys, vec!["r0", "r3"]);

        let rec_slice = vec![state.records["r0"].clone()];
        state
            .storage
            .save_session("Saved Session", &rec_slice)
            .expect("save archive");
    }

    {
        let mut reopened = EngineState::open(&dir.path, 47821, None).expect("reopen");
        assert_eq!(reopened.records["r0"].pinned, Some(true));

        let cleared = reopened.clear_unpinned_captures().expect("clear unpinned");
        assert_eq!(cleared, 1);
        assert!(
            reopened.records.contains_key("r0"),
            "pinned record must remain"
        );
        assert!(
            !reopened.records.contains_key("r3"),
            "unpinned record must be cleared"
        );
        assert_eq!(
            reopened
                .storage
                .list_sessions()
                .expect("list sessions")
                .len(),
            1
        );

        reopened
            .storage
            .shutdown_cleanup(false)
            .expect("shutdown cleanup");
        assert_eq!(
            reopened
                .storage
                .list_sessions()
                .expect("list sessions")
                .len(),
            1
        );
    }

    let after_shutdown = EngineState::open(&dir.path, 47821, None).expect("reopen");
    assert!(
        after_shutdown.records.is_empty(),
        "live captures should be empty"
    );
    assert_eq!(
        after_shutdown
            .storage
            .list_sessions()
            .expect("list sessions")
            .len(),
        1
    );
}

#[test]
fn storage_config_and_workspace_atomic_rollback_on_failure() {
    let dir = TempDir::new("rollback");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open");
    let folder = state
        .create_folder(FolderMutation {
            name: Some("Auth".to_string()),
            kind: Some("breakpoints".to_string()),
            ..Default::default()
        })
        .expect("create folder");

    let rule = Rule {
        id: "r1".to_string(),
        pattern: "*".to_string(),
        method: "*".to_string(),
        stages: vec!["request".to_string()],
        script: None,
        breakpoint: Some(true),
        enabled: Some(true),
        order: None,
        folder_id: Some(folder.id.clone()),
        extra: Default::default(),
    };
    let (_, rev) = state
        .put_rules(Some(0), vec![rule.clone()])
        .expect("put rules");
    assert_eq!(rev, 1);

    state
        .storage
        .connection()
        .execute_batch(
            "CREATE TRIGGER reject_folders BEFORE INSERT ON config WHEN NEW.key = 'folders' \
             BEGIN SELECT RAISE(ABORT, 'disk failure'); END;",
        )
        .expect("create trigger");

    let mut ws = state.workspace_snapshot();
    ws.tls_domains = vec!["new.example.test".to_string()];
    ws.folders.clear();
    ws.rules[0].folder_id = None;
    let err = state
        .apply_workspace(ws)
        .expect_err("must fail & roll back");
    assert!(
        matches!(err, CoreError::Storage(_)),
        "expected Storage error, got {err:?}"
    );

    assert!(
        state.settings.tls_domains.is_empty(),
        "tls_domains must roll back"
    );
    assert_eq!(state.folders.len(), 1);
    assert_eq!(state.rules, vec![rule.clone()]);
    let reloaded = state.storage.load_config(None).expect("load config");
    assert_eq!(reloaded.rules, vec![rule]);
    assert_eq!(reloaded.folders.len(), 1);
}

#[test]
fn archives_v2_crud_export_import_and_validation() {
    let dir = TempDir::new("archives");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open");

    let mut rec = make_record("cap-1", "https://api.example.test/v1", 10.0, 1);
    rec.device_id = Some("ios-simulator:UDID-123".to_string());
    rec.device_name = Some("iPhone 16 Pro".to_string());
    rec.device_kind = Some("iosSimulator".to_string());
    rec.application = Some(ApplicationInfo {
        id: Some("bundle:com.test.app".to_string()),
        name: Some("TestApp".to_string()),
        kind: Some("application".to_string()),
        pid: Some(42),
        bundle_id: Some("com.test.app".to_string()),
        platform: Some("ios".to_string()),
        icon: Some("data:image/png;base64,iVBORw0KGgo=".to_string()),
        ..Default::default()
    });
    state.save_record(rec.clone()).expect("save record");

    let meta = state
        .storage
        .save_session("Before fix", &[rec.clone()])
        .expect("save session");
    assert_eq!(meta.name, "Before fix");
    assert_eq!(meta.record_count, 1);

    let detail = state.storage.load_session(&meta.id).expect("load session");
    assert!(detail.read_only, "loaded session detail must be read-only");
    assert_eq!(
        detail.records[0].device_id.as_deref(),
        Some("ios-simulator:UDID-123")
    );
    assert_eq!(
        detail.records[0].device_name.as_deref(),
        Some("iPhone 16 Pro")
    );

    let renamed = state
        .storage
        .rename_session(&meta.id, "After review")
        .expect("rename");
    assert_eq!(renamed.name, "After review");

    let mut ndjson = Vec::new();
    state
        .storage
        .write_session_v2_ndjson(&meta.id, &mut ndjson)
        .expect("export v2");
    let imported = state
        .storage
        .import_session_v2_ndjson(&mut Cursor::new(&ndjson))
        .expect("import v2");
    assert_eq!(imported.name, "After review");
    assert_eq!(imported.record_count, 1);
    let imported_rec = state
        .storage
        .load_session_record(&imported.id, "cap-1")
        .expect("load imported record");
    assert_eq!(imported_rec["archiveSnapshot"], json!(true));
    assert!(
        imported_rec["application"].get("icon").is_none(),
        "imported icon must be stripped"
    );

    let too_long = "x".repeat(257);
    let bad_ndjson = format!(
        "{}\n{}\n",
        json!({"format":"streamglass-session","version":2,"name":"Bad","recordCount":1}),
        json!({
            "id": "r1",
            "url": "https://a.test/",
            "method": "GET",
            "device": "127.0.0.1",
            "startedAt": 1.0,
            "state": "complete",
            "deviceId": too_long
        })
    );
    let err = state
        .storage
        .import_session_v2_ndjson(&mut Cursor::new(bad_ndjson.as_bytes()))
        .expect_err("reject >256 deviceId");
    assert!(
        matches!(err, CoreError::Validation(_)),
        "expected Validation error, got {err:?}"
    );

    let mismatched = format!(
        "{}\n{}\n",
        json!({"format":"streamglass-session","version":2,"name":"Mismatch","recordCount":2}),
        json!({
            "id": "r1",
            "url": "https://a.test/",
            "method": "GET",
            "device": "127.0.0.1",
            "startedAt": 1.0,
            "state": "complete"
        })
    );
    assert!(
        state
            .storage
            .import_session_v2_ndjson(&mut Cursor::new(mismatched.as_bytes()))
            .is_err(),
        "mismatched recordCount must fail"
    );
    assert_eq!(
        state.storage.list_sessions().expect("list sessions").len(),
        2
    );

    let mut v1_json = Vec::new();
    let rec_ref = state.records.get("cap-1").expect("cap-1 present");
    state
        .storage
        .write_export_all_v1_json(&[rec_ref], &mut v1_json)
        .expect("export-all v1");
    let v1_val: Value = serde_json::from_slice(&v1_json).expect("parse v1 json");
    assert_eq!(v1_val["version"], 1);
    assert_eq!(v1_val["recordCount"], 1);
    assert!(
        state
            .storage
            .import_session_v2_ndjson(&mut Cursor::new(&v1_json))
            .is_err(),
        "v1 archive cannot be imported as v2"
    );

    state
        .storage
        .delete_session(&meta.id)
        .expect("delete session");
    assert_eq!(
        state.storage.list_sessions().expect("list sessions").len(),
        1
    );
}

#[test]
fn lan_guard_24h_ttl_connection_closure_and_destination_policy() {
    let mut settings = Settings::default();
    let mut guard = LanGuard::new();

    assert!(
        guard
            .client_connected(&mut settings, "127.0.0.1", 1000.0)
            .allowed,
        "IPv4 loopback must be allowed"
    );
    assert!(
        guard
            .client_connected(&mut settings, "::ffff:127.0.0.1", 1000.0)
            .allowed,
        "IPv4-mapped loopback must be allowed"
    );

    let res = guard.client_connected(&mut settings, "192.168.1.30", 1000.0);
    assert!(!res.allowed, "unknown LAN client must be refused");
    assert_eq!(res.error.as_deref(), Some(DEVICE_REFUSED));
    assert_eq!(guard.requests_snapshot().len(), 1);

    let dec = guard
        .decide(&mut settings, "192.168.1.30", true, 1000.0)
        .expect("approve");
    assert!(dec.allowed, "approval decision should report allowed");
    assert!(
        guard.requests_snapshot().is_empty(),
        "approved request should be removed"
    );
    assert_eq!(settings.lan_devices, vec!["192.168.1.30"]);

    guard.register_connection("conn-phone-1", "192.168.1.30");

    let prune_before = guard.prune(&mut settings, 1000.0 + DEVICE_TTL_SECONDS - 1.0);
    assert!(
        prune_before.expired_ips.is_empty(),
        "device should not expire before 24h"
    );
    assert!(
        guard
            .client_connected(
                &mut settings,
                "192.168.1.30",
                1000.0 + DEVICE_TTL_SECONDS - 1.0
            )
            .allowed,
        "approved client should remain allowed before 24h"
    );

    let prune_at = guard.prune(&mut settings, 1000.0 + DEVICE_TTL_SECONDS);
    assert_eq!(prune_at.expired_ips, vec!["192.168.1.30"]);
    assert_eq!(prune_at.closed_connection_ids, vec!["conn-phone-1"]);
    assert!(
        settings.lan_devices.is_empty(),
        "expired device should be removed"
    );

    guard
        .decide(&mut settings, "192.168.1.30", true, 200_000.0)
        .expect("re-approve");
    let revoke = guard
        .decide(&mut settings, "192.168.1.30", false, 200_010.0)
        .expect("revoke");
    assert_eq!(revoke.revoked_ips, vec!["192.168.1.30"]);
    assert_eq!(revoke.closed_connection_ids, vec!["conn-phone-1"]);

    for addr in [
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
    ] {
        let ip: IpAddr = addr.parse().expect("valid IP");
        assert!(is_restricted_addr(ip), "expected restricted: {addr}");
    }
    for addr in ["93.184.216.34", "2606:4700::1111", "64:ff9b::808:808"] {
        let ip: IpAddr = addr.parse().expect("valid IP");
        assert!(!is_restricted_addr(ip), "expected global: {addr}");
    }

    let policy = LanDestinationPolicy {
        management_port: 47821,
        proxy_port: 9090,
        allowed_destinations: validate_destinations(&[
            "*.staging.example.test".to_string(),
            "10.20.0.0/16".to_string(),
        ])
        .expect("valid destinations"),
        setup_port: None,
    };
    let mac_ip: IpAddr = "127.0.0.1".parse().expect("valid IP");
    assert!(
        guard
            .blocked_reason_with_probe(&policy, "localhost", &[mac_ip], 9090, |_| true)
            .is_some(),
        "proxy port on this Mac must be blocked"
    );
    assert!(
        guard
            .blocked_reason_with_probe(&policy, "localhost", &[mac_ip], 8081, |_| true)
            .is_none(),
        "Metro port 8081 must be allowed"
    );
    assert!(
        guard
            .blocked_reason_with_probe(&policy, "localhost", &[mac_ip], 3000, |_| true)
            .is_some(),
        "unapproved dev port 3000 must be blocked"
    );
    assert!(
        guard
            .blocked_reason_with_probe(
                &policy,
                "api.staging.example.test",
                &["10.99.0.1".parse().expect("valid IP")],
                443,
                |_| false,
            )
            .is_none(),
        "allowed wildcard domain must be reachable"
    );
    assert!(
        guard
            .blocked_reason_with_probe(
                &policy,
                "10.21.0.1",
                &["10.21.0.1".parse().expect("valid IP")],
                443,
                |_| false,
            )
            .is_some(),
        "unapproved private CIDR must be blocked"
    );
}

#[test]
fn security_boundary_and_hmac_approval_stamps() {
    let token = "synthetic-management-token";
    assert!(validate_host(Some("127.0.0.1:47821"), 47821).is_ok());
    assert!(validate_host(Some("localhost:47821"), 47821).is_ok());
    assert!(validate_host(Some("evil.test:47821"), 47821).is_err());

    assert!(validate_origin(Some("app://streamglass"), 47821, false).is_ok());
    assert!(validate_origin(Some("http://127.0.0.1:5173"), 47821, false).is_err());
    assert!(validate_origin(Some("http://127.0.0.1:5173"), 47821, true).is_ok());

    assert!(verify_bearer_token(Some("Bearer synthetic-management-token"), token).is_ok());
    assert!(verify_bearer_token(Some("Bearer wrong"), token).is_err());
    assert!(verify_bearer_token(Some("synthetic-management-token"), token).is_err());
    assert!(verify_bearer_token(None, token).is_err());

    let sample = json!(["\x7f", "é", "😀", {"b": 1, "a": 2}]);
    let canon = canonical_python_json(&sample).expect("canonical");
    assert_eq!(canon, r#"["\u007f","\u00e9","\ud83d\ude00",{"a":2,"b":1}]"#);

    let value = json!({"url": "https://staging.example.test/"});
    let approval = redirect_gate_approval(
        "gate-1",
        &value,
        ("https", "api.example.test", 443),
        ("https", "staging.example.test", 443),
    )
    .expect("compute")
    .expect("redirect produces approval");
    assert_eq!(approval.kind, "redirect");
    assert_eq!(approval.stamp.len(), 64);

    let key = b"synthetic-approval-key";
    let sig = sign_approval_stamp(key, &approval.stamp).expect("sign");
    assert!(
        verify_approval_stamp(key, &approval.stamp, Some(&sig)),
        "valid HMAC stamp must verify"
    );
    assert!(
        !verify_approval_stamp(key, &approval.stamp, Some(&approval.stamp)),
        "raw SHA-256 stamp without HMAC must not verify"
    );
    assert!(
        !verify_approval_stamp(b"", &approval.stamp, Some(&sig)),
        "empty approval key must reject"
    );

    let other_val = json!({"url": "https://staging.example.test/other"});
    let other_approval = redirect_gate_approval(
        "gate-1",
        &other_val,
        ("https", "api.example.test", 443),
        ("https", "staging.example.test", 443),
    )
    .expect("compute other")
    .expect("redirect produces approval");
    assert_ne!(approval.stamp, other_approval.stamp);
    assert!(
        !verify_approval_stamp(key, &other_approval.stamp, Some(&sig)),
        "modified edit must fail verification"
    );
}

#[test]
fn large_body_streaming_preview_and_bounded_decode() {
    assert_eq!(
        decide_response_buffering(
            "GET",
            200,
            &[(
                "content-length".to_string(),
                (MAX_BUFFERED_BODY + 1).to_string()
            )],
            false,
        ),
        LargeBodyDecision::StreamWithPreview
    );
    assert_eq!(
        decide_response_buffering("GET", 200, &[], false),
        LargeBodyDecision::DeferUnknownLength
    );

    let mut acc = StreamPreviewAccumulator::new();
    let chunk1 = vec![b'a'; 50 * 1024];
    let chunk2 = vec![b'b'; 50 * 1024];
    assert_eq!(acc.observe_chunk(&chunk1), Some(LARGE_BODY_WARNING));
    assert_eq!(acc.observe_chunk(&chunk2), None);
    assert_eq!(acc.total_bytes, 100 * 1024);
    assert_eq!(acc.preview.len(), LARGE_BODY_PREVIEW_LIMIT);

    let msg = acc.finalize(
        vec![("content-type".to_string(), "text/plain".to_string())],
        200,
    );
    assert_eq!(msg.body_unavailable, Some(true));
    assert_eq!(msg.body_bytes, Some(100 * 1024));
    assert_eq!(
        msg.body_preview_bytes,
        Some(LARGE_BODY_PREVIEW_LIMIT as u64)
    );
    assert_eq!(msg.body_preview_encoding.as_deref(), Some("raw-utf8"));
    assert!(
        msg.body.is_empty(),
        "streamed preview must leave body empty"
    );
    assert!(
        msg.body_base64.is_empty(),
        "streamed preview must leave bodyBase64 empty"
    );

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(&vec![b'x'; 200]).expect("write gz");
    let compressed = gz.finish().expect("finish gz");
    let decoded = decode_preview(&compressed, "gzip", 50).expect("bounded gz");
    assert_eq!(decoded.len(), 51);

    let orig = vec![("content-length".to_string(), "99999999".to_string())];
    assert!(validate_streamed_header_edit(&orig, &orig, 200, true).is_err());
    assert!(validate_streamed_header_edit(&orig, &[], 200, false).is_err());
    assert!(validate_streamed_header_edit(&orig, &[], 204, false).is_ok());
}

#[test]
fn state_etag_since_deltas_compact_after_event_delete_and_cas() {
    let dir = TempDir::new("state-deltas");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open");

    let mut rec_a = make_record("a", "https://api.example.test/a", 100.0, 3);
    rec_a.application = Some(ApplicationInfo {
        id: Some("app-1".to_string()),
        name: Some("App".to_string()),
        kind: Some("application".to_string()),
        icon: Some("data:image/png;base64,AAA=".to_string()),
        ..Default::default()
    });
    let mut rec_b = make_record("b", "https://api.example.test/b", 200.0, 0);
    rec_b.device_id = Some("ios-simulator:SIM1".to_string());
    rec_b.device = "127.0.0.1".to_string();

    state.save_record(rec_a).expect("save a");
    state.save_record(rec_b).expect("save b");

    let (etag1, full_body) = state.state_json(None).expect("full state_json");
    let full: Value = serde_json::from_str(&full_body).expect("parse full json");
    assert_eq!(full["records"][0]["id"], "b");
    assert_eq!(full["records"][1]["id"], "a");
    assert!(
        full["records"][1]["application"].get("icon").is_none(),
        "row application object must omit inline icon"
    );
    assert_eq!(
        full["applicationIcons"]["app-1"],
        "data:image/png;base64,AAA="
    );

    let since = format!(
        "{}:{}",
        full["instance"].as_str().expect("instance"),
        full["revision"]
    );

    let mut updated_a = state.records["a"].clone();
    updated_a.annotation = Some(CaptureAnnotation {
        note: "updated".to_string(),
        color: "blue".to_string(),
    });
    state.save_record(updated_a).expect("update a");

    let (etag2, delta_body) = state.state_json(Some(&since)).expect("delta state_json");
    assert_ne!(etag1, etag2);
    let delta: Value = serde_json::from_str(&delta_body).expect("parse delta json");
    assert_eq!(delta["delta"], json!(true));
    assert_eq!(delta["ids"], json!(["b", "a"]));
    assert_eq!(delta["rows"].as_array().expect("rows array").len(), 1);
    assert_eq!(delta["rows"][0]["id"], "a");
    assert!(
        delta.get("applicationIcons").is_none(),
        "delta must omit unchanged applicationIcons"
    );

    let (_, fallback_body) = state
        .state_json(Some("other:0"))
        .expect("fallback state_json");
    let fallback: Value = serde_json::from_str(&fallback_body).expect("parse fallback json");
    assert!(
        fallback.get("delta").is_none(),
        "mismatched instance must return full snapshot"
    );
    assert!(
        fallback.get("records").is_some(),
        "full snapshot must include records"
    );

    let compact = state
        .get_record_detail("a", true, Some(2))
        .expect("compact detail");
    assert_eq!(compact["eventsFrom"], 2);
    let evs = compact["events"].as_array().expect("events array");
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0]["sequence"], 3);
    assert!(evs[0].get("raw").is_none(), "compact event must omit raw");
    assert!(
        evs[0].get("rawBase64").is_none(),
        "compact event must omit rawBase64"
    );

    let reset = state
        .get_record_detail("a", true, Some(99))
        .expect("reset detail");
    assert_eq!(reset["eventsFrom"], 0);
    assert_eq!(reset["events"].as_array().expect("events array").len(), 3);

    let deleted_local = state
        .delete_records(None, Some("127.0.0.1"))
        .expect("delete local");
    assert_eq!(deleted_local, 1);
    assert!(
        !state.records.contains_key("a"),
        "record a should be deleted"
    );
    assert!(state.records.contains_key("b"), "record b should remain");
    let deleted_sim = state
        .delete_records(None, Some("ios-simulator:SIM1"))
        .expect("delete sim");
    assert_eq!(deleted_sim, 1);
    assert!(state.records.is_empty(), "all records should be deleted");

    state
        .update_settings(
            SettingsUpdate {
                tls_domains: Some(vec!["desktop.example.test".to_string()]),
                ..Default::default()
            },
            false,
        )
        .expect("set desktop tls domain");
    let conflict = state
        .update_settings(
            SettingsUpdate {
                tls_domains: Some(vec!["agent.example.test".to_string()]),
                mcp_tls_baseline: Some(vec![]),
                ..Default::default()
            },
            false,
        )
        .expect_err("CAS conflict");
    assert!(matches!(conflict, CoreError::RevisionConflict(_)));
    assert_eq!(
        state.settings.tls_domains,
        vec!["desktop.example.test".to_string()]
    );

    state
        .update_settings(
            SettingsUpdate {
                tls_domains: Some(vec!["agent.example.test".to_string()]),
                mcp_tls_baseline: Some(vec!["desktop.example.test".to_string()]),
                ..Default::default()
            },
            false,
        )
        .expect("matching CAS succeeds");
    assert_eq!(
        state.settings.tls_domains,
        vec!["agent.example.test".to_string()]
    );
}

#[test]
fn rules_folders_cascade_traffic_tools_productivity_and_device_identity() {
    let mut state = EngineState::open_in_memory(47821).expect("in-memory state");

    assert!(matches!(
        state.put_rules(None, vec![]),
        Err(CoreError::RevisionRequired(_))
    ));
    assert!(matches!(
        state.put_rules(Some(99), vec![]),
        Err(CoreError::RevisionConflict(_))
    ));

    let outer = state
        .create_folder(FolderMutation {
            name: Some("  Outer  ".to_string()),
            kind: Some("breakpoints".to_string()),
            order: Some(1.5),
            ..Default::default()
        })
        .expect("create outer folder");
    assert_eq!(outer.name, "Outer");
    let inner = state
        .create_folder(FolderMutation {
            name: Some("Inner".to_string()),
            kind: Some("breakpoints".to_string()),
            parent_id: Some(Some(outer.id.clone())),
            ..Default::default()
        })
        .expect("create inner folder");

    let make_rule = |id: &str, folder_id: Option<&str>, order: Option<f64>| -> Rule {
        let mut extra = serde_json::Map::new();
        extra.insert("legacyExtra".to_string(), json!({"preserved": true}));
        Rule {
            id: id.to_string(),
            pattern: format!("*/{id}"),
            method: "*".to_string(),
            stages: vec!["request".to_string()],
            script: None,
            breakpoint: Some(true),
            enabled: Some(true),
            order,
            folder_id: folder_id.map(str::to_string),
            extra,
        }
    };

    let (saved_rules, rev) = state
        .put_rules(
            Some(state.rules_revision),
            vec![
                make_rule("deep", Some(&inner.id), None),
                make_rule("b", None, Some(2.0)),
                make_rule("in-outer", Some(&outer.id), None),
                make_rule("a", None, Some(1.0)),
            ],
        )
        .expect("put_rules");
    assert_eq!(rev, 1);
    let ids: Vec<&str> = saved_rules.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["a", "deep", "in-outer", "b"]);
    assert_eq!(
        saved_rules[0].extra["legacyExtra"],
        json!({"preserved": true})
    );

    state
        .update_folder(
            &outer.id,
            FolderMutation {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .expect("disable outer folder");
    let enabled_map: HashMap<&str, Option<bool>> = state
        .rules
        .iter()
        .map(|r| (r.id.as_str(), r.enabled))
        .collect();
    assert_eq!(enabled_map["a"], Some(true));
    assert_eq!(enabled_map["deep"], Some(false));
    assert_eq!(enabled_map["in-outer"], Some(false));
    assert_eq!(enabled_map["b"], Some(true));

    state.delete_folder(&outer.id).expect("delete outer folder");
    let inner_after = state
        .folders
        .iter()
        .find(|f| f.id == inner.id)
        .expect("inner folder lifted");
    assert_eq!(inner_after.parent_id, None);
    let in_outer_after = state
        .rules
        .iter()
        .find(|r| r.id == "in-outer")
        .expect("in-outer rule lifted");
    assert_eq!(in_outer_after.folder_id, None);

    let legacy_prod = ProductivityConfig::from_legacy_value(json!({
        "journey": {"paths": ["$.searchId"], "headers": ["x-request-id"], "inventoryPath": ""},
        "watches": [{
            "id": "w1",
            "name": "Search",
            "source": "request",
            "path": "$.searchId",
            "script": "return values;"
        }],
        "assertions": [],
        "views": []
    }))
    .expect("migrate legacy watches");
    assert!(
        legacy_prod.validate().is_ok(),
        "migrated productivity config should validate"
    );
    assert_eq!(legacy_prod.fields[0].locations[0].pattern, "*");

    let mut too_long_prod = legacy_prod.clone();
    too_long_prod.fields[0].script = Some("a".repeat(16385));
    assert!(
        too_long_prod.validate().is_err(),
        "script > 16384 chars must fail"
    );

    let valid_dev = DeviceIdentity::validate(
        true,
        Some(&json!({
            "id": "ios-simulator:UDID-1",
            "name": "  iPhone 16 Pro  ",
            "kind": "iosSimulator",
            "platform": "ios"
        })),
    );
    assert_eq!(valid_dev.device_id.as_deref(), Some("ios-simulator:UDID-1"));
    assert_eq!(valid_dev.device_name.as_deref(), Some("iPhone 16 Pro"));
    assert_eq!(
        DeviceIdentity::validate(
            false,
            Some(&json!({"id": "ios-simulator:UDID-1", "name": "iPhone"}))
        ),
        DeviceIdentity::default()
    );
}

#[test]
fn shared_state_inspected_budget_and_lan_queue_cap() {
    let state = EngineState::open_in_memory(47821)
        .expect("open")
        .wrap_shared();
    {
        let mut guard = state.write();
        guard.set_retention_limits(RetentionLimits {
            limited_records: 2,
            limited_bytes: MAX_LIMITED_BYTES,
            inspected_records: 10,
        });
        guard
            .update_settings(
                SettingsUpdate {
                    tls_domains: Some(vec!["api.example.test".to_string()]),
                    ..Default::default()
                },
                false,
            )
            .expect("update tls_domains");

        guard
            .save_record(make_record("ins-1", "https://api.example.test/1", 1.0, 0))
            .expect("save inspected");
        for i in 1..=4 {
            guard
                .save_record(make_record(
                    &format!("oth-{i}"),
                    &format!("https://other.example.test/{i}"),
                    (i + 1) as f64,
                    0,
                ))
                .expect("save limited");
        }
        assert!(
            guard.records.contains_key("ins-1"),
            "inspected record stays exempt"
        );
        assert!(
            !guard.records.contains_key("oth-1"),
            "oldest limited record evicted"
        );
        assert!(
            !guard.records.contains_key("oth-2"),
            "second oldest limited record evicted"
        );
        assert!(
            guard.records.contains_key("oth-3"),
            "newer limited record kept"
        );
        assert!(
            guard.records.contains_key("oth-4"),
            "newest limited record kept"
        );

        let mut settings = guard.settings.clone();
        for i in 0..32 {
            assert!(
                !guard
                    .lan_guard
                    .client_connected(&mut settings, &format!("10.1.0.{i}"), 100.0)
                    .allowed,
                "unapproved LAN client must be refused"
            );
        }
        assert_eq!(guard.lan_guard.requests_snapshot().len(), 32);
        guard
            .lan_guard
            .client_connected(&mut settings, "10.2.0.1", 100.0);
        assert!(
            !guard
                .lan_guard
                .requests_snapshot()
                .iter()
                .any(|r| r.address == "10.2.0.1"),
            "33rd device must be dropped when queue is full"
        );
        guard
            .lan_guard
            .decide(&mut settings, "10.1.0.1", false, 101.0)
            .expect("deny one slot");
        guard
            .lan_guard
            .client_connected(&mut settings, "10.2.0.1", 102.0);
        assert!(
            guard
                .lan_guard
                .requests_snapshot()
                .iter()
                .any(|r| r.address == "10.2.0.1"),
            "33rd device should reclaim denied slot"
        );
    }

    let read_guard = state.read();
    assert_eq!(read_guard.records.len(), 3);
}

#[test]
fn message_value_decoded_over_limit_keeps_preview_and_raw_base64() {
    let big = vec![b'A'; MAX_BODY + 1024];
    let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
    gz.write_all(&big).expect("write gz");
    let compressed = gz.finish().expect("finish gz");
    assert!(
        compressed.len() < MAX_BODY,
        "compressed payload should fit under 8 MiB"
    );

    let msg = build_message_value(
        vec![("content-encoding".to_string(), "gzip".to_string())],
        Some(&compressed),
        false,
        None,
        Some(200),
    );
    assert_eq!(msg.body_unavailable, Some(true));
    assert!(
        msg.body.is_empty(),
        "oversized decoded body must be omitted"
    );
    assert!(
        !msg.body_base64.is_empty(),
        "raw base64 under 8 MiB should be retained"
    );
    assert_eq!(msg.size, None);
    assert_eq!(msg.encoded_size, Some(compressed.len() as u64));
    assert_eq!(msg.body_preview.as_deref().map(str::len), Some(MAX_PREVIEW));
}

#[test]
fn phase_1b_engine_state_search_codecs_fields_assertions_and_fixtures() {
    let dir = TempDir::new("phase1b");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open");

    let codec = CodecProfile {
        id: "aes-1".to_string(),
        name: "AES".to_string(),
        enabled: true,
        pattern: "https://api.example.test/*".to_string(),
        bundle_id: None,
        kind: "aes-cbc".to_string(),
        compression: "gzip".to_string(),
        key_format: "base64".to_string(),
        decode_source: None,
        encode_source: None,
        allow_editing: true,
    };
    state.put_codecs(vec![codec]).expect("put codecs");
    let key_b64 = STANDARD.encode([b'k'; 16]);
    assert!(
        state.set_codec_key("aes-1", &key_b64).expect("set key"),
        "setting valid key should return true"
    );
    let stored: String = state
        .storage
        .connection()
        .query_row("SELECT value FROM config WHERE key='codecs'", [], |r| {
            r.get(0)
        })
        .expect("query codecs");
    assert!(
        !stored.contains(&key_b64),
        "session key must never be persisted"
    );
    assert!(
        !state.set_codec_key("aes-1", "").expect("clear key"),
        "clearing key should return false"
    );

    let prod = ProductivityConfig {
        journey: JourneyGroup::default(),
        fields: vec![CustomFieldConfig {
            id: "f1".to_string(),
            name: "Search".to_string(),
            locations: vec![FieldLocation {
                pattern: "*".to_string(),
                method: "*".to_string(),
                source: "response".to_string(),
                path: "$.searchId".to_string(),
            }],
            script: Some("function onCustomField(v){return v}".to_string()),
        }],
        assertions: vec![AssertionConfig {
            id: "a1".to_string(),
            name: "Has searchId".to_string(),
            enabled: true,
            pattern: "*".to_string(),
            method: "*".to_string(),
            kind: "required-field".to_string(),
            path: "$.searchId".to_string(),
            source: "response".to_string(),
            event_name: String::new(),
            timeout_ms: 500,
        }],
        views: vec![],
    };
    state.put_productivity(0, prod).expect("put productivity");

    let mut rec = make_record("cap-1", "https://api.example.test/v1", 100.0, 0);
    rec.response.as_mut().expect("response present").body = r#"{"searchId":"s-99"}"#.to_string();
    state.save_record(rec).expect("save record");

    let (_, snap1) = state.state_json(None).expect("state_json");
    let v1: Value = serde_json::from_str(&snap1).expect("parse json");
    assert!(
        v1["records"][0].get("fields").is_none(),
        "state snapshot before scripted worker runs must omit raw inputs"
    );

    struct PrefixRunner;
    impl CustomFieldScriptRunner for PrefixRunner {
        fn evaluate_custom_field(
            &self,
            req: CustomFieldScriptRequest,
        ) -> Result<Vec<Value>, CoreError> {
            Ok(req
                .values
                .into_iter()
                .map(|s| Value::String(format!("id:{s}")))
                .collect())
        }
    }
    let evaluated = state
        .evaluate_record_fields("cap-1", Some(&PrefixRunner), true)
        .expect("evaluate fields");
    assert_eq!(evaluated["fields"][0]["values"], json!(["id:s-99"]));

    let (_, snap2) = state.state_json(None).expect("state_json 2");
    let v2: Value = serde_json::from_str(&snap2).expect("parse json 2");
    assert_eq!(v2["records"][0]["fields"][0]["values"], json!(["id:s-99"]));

    assert_eq!(
        state
            .search("response", "s-99", "contains")
            .expect("search")
            .ids,
        vec!["cap-1"]
    );

    assert!(
        state.refresh_assertion_summaries(101.0),
        "assertion summaries should change"
    );
    assert_eq!(state.assertion_summaries["cap-1"].pass, 1);

    let fixture = state
        .build_fixture_from_record("cap-1", Some("Saved"), false)
        .expect("build fixture");
    assert!(!fixture.enabled, "new fixture must be disabled");
    assert_eq!(fixture.pattern, "https://api.example.test/v1");
}

#[test]
fn snapshot_unchanged_rows_keep_arc_identity_and_changed_record_updates() {
    use std::sync::Arc;

    let dir = TempDir::new("snapshot-arc-identity");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open state");

    state
        .save_record(make_record("r1", "https://example.test/1", 100.0, 0))
        .unwrap();
    state
        .save_record(make_record("r2", "https://example.test/2", 200.0, 0))
        .unwrap();
    state
        .save_record(make_record("r3", "https://example.test/3", 300.0, 0))
        .unwrap();

    let (rows1, icons1) = state.snapshot_rows_and_icons();
    assert_eq!(
        rows1.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["r3", "r2", "r1"]
    );

    // Identical state reuses both outer list Arc and icons Arc.
    let (rows2, icons2) = state.snapshot_rows_and_icons();
    assert!(Arc::ptr_eq(&rows1, &rows2));
    assert!(Arc::ptr_eq(&icons1, &icons2));

    // Unrelated config change does not rebuild rows or break Arc identity.
    state
        .update_settings(
            SettingsUpdate {
                capture_paused: Some(true),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    let (rows3, icons3) = state.snapshot_rows_and_icons();
    assert!(Arc::ptr_eq(&rows1, &rows3));
    assert!(Arc::ptr_eq(&icons1, &icons3));

    // Updating r2 yields a new Arc for r2 with new content, while r1 and r3 keep their Arcs.
    let mut updated = state.records["r2"].clone();
    updated.status_code = Some(503);
    updated.pinned = Some(true);
    state.save_record(updated).unwrap();

    let (rows4, _) = state.snapshot_rows_and_icons();
    assert!(!Arc::ptr_eq(&rows1, &rows4));
    assert!(
        Arc::ptr_eq(&rows1[0], &rows4[0]),
        "r3 must keep Arc identity"
    );
    assert!(
        !Arc::ptr_eq(&rows1[1], &rows4[1]),
        "r2 must produce a new Arc"
    );
    assert!(
        Arc::ptr_eq(&rows1[2], &rows4[2]),
        "r1 must keep Arc identity"
    );
    assert_eq!(rows4[1].status_code, Some(503));
    assert!(rows4[1].pinned);
    assert!(rows4[1].rev > rows1[1].rev);

    // Pending gate pause/resolve updates only the gated record's Arc.
    state.insert_pending_gate(
        streamglass_core::PendingGate {
            token: "tok-1".into(),
            record_id: "r1".into(),
            stage: "response".into(),
            value: Value::Null,
            url: None,
            method: None,
            matched_rules: Vec::new(),
            paused_at: None,
        },
        Value::Null,
    );
    let (rows5, _) = state.snapshot_rows_and_icons();
    assert!(
        Arc::ptr_eq(&rows4[0], &rows5[0]),
        "r3 keeps Arc on gate open"
    );
    assert!(
        Arc::ptr_eq(&rows4[1], &rows5[1]),
        "r2 keeps Arc on gate open"
    );
    assert!(
        !Arc::ptr_eq(&rows4[2], &rows5[2]),
        "r1 updates on gate open"
    );
    assert_eq!(rows5[2].state, "paused");

    state.resolve_pending_gate("tok-1").unwrap();
    let (rows6, _) = state.snapshot_rows_and_icons();
    assert!(Arc::ptr_eq(&rows5[0], &rows6[0]));
    assert!(Arc::ptr_eq(&rows5[1], &rows6[1]));
    assert!(!Arc::ptr_eq(&rows5[2], &rows6[2]));
    assert_eq!(rows6[2].state, "pending");
}

#[test]
fn snapshot_ordering_after_insert_evict_and_started_at_ties() {
    use std::sync::Arc;

    let dir = TempDir::new("snapshot-ordering");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open state");
    state.set_retention_limits(RetentionLimits {
        limited_records: 4,
        limited_bytes: MAX_LIMITED_BYTES,
        inspected_records: MAX_INSPECTED_RECORDS,
    });

    state
        .save_record(make_record("oldest", "https://example.test/old", 100.0, 0))
        .unwrap();
    state
        .save_record(make_record("tie-a", "https://example.test/ta", 200.0, 0))
        .unwrap();
    state
        .save_record(make_record("tie-c", "https://example.test/tc", 200.0, 0))
        .unwrap();
    state
        .save_record(make_record("tie-b", "https://example.test/tb", 200.0, 0))
        .unwrap();

    let (rows1, _) = state.snapshot_rows_and_icons();
    assert_eq!(
        rows1.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["tie-c", "tie-b", "tie-a", "oldest"]
    );

    // Insert a newer record: exceeds limited_records=4 so "oldest" is evicted.
    state
        .save_record(make_record("newest", "https://example.test/new", 300.0, 0))
        .unwrap();
    let (rows2, _) = state.snapshot_rows_and_icons();
    assert_eq!(
        rows2.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["newest", "tie-c", "tie-b", "tie-a"]
    );
    // Surviving unchanged tie rows keep their exact Arcs across insert + evict.
    assert!(Arc::ptr_eq(&rows1[0], &rows2[1]));
    assert!(Arc::ptr_eq(&rows1[1], &rows2[2]));
    assert!(Arc::ptr_eq(&rows1[2], &rows2[3]));

    // Changing started_at moves the record in the order while other rows keep their Arcs.
    let mut moved = state.records["tie-a"].clone();
    moved.started_at = 400.0;
    state.save_record(moved).unwrap();
    let (rows3, _) = state.snapshot_rows_and_icons();
    assert_eq!(
        rows3.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["tie-a", "newest", "tie-c", "tie-b"]
    );
    assert!(Arc::ptr_eq(&rows2[0], &rows3[1]));
    assert!(Arc::ptr_eq(&rows2[1], &rows3[2]));
    assert!(Arc::ptr_eq(&rows2[2], &rows3[3]));

    // Explicit delete renumbers remaining rows sequentially from 1 (oldest first).
    state.delete_records(Some("tie-c"), None).unwrap();
    let (rows4, _) = state.snapshot_rows_and_icons();
    assert_eq!(
        rows4.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["tie-a", "newest", "tie-b"]
    );
    assert_eq!(
        rows4.iter().map(|r| r.seq).collect::<Vec<_>>(),
        vec![Some(3), Some(2), Some(1)]
    );

    // Deleting the highest-numbered capture keeps remaining row numbers and Arc identities intact.
    state.delete_records(Some("tie-a"), None).unwrap();
    let (rows5, _) = state.snapshot_rows_and_icons();
    assert_eq!(
        rows5.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        vec!["newest", "tie-b"]
    );
    assert!(Arc::ptr_eq(&rows4[1], &rows5[0]));
    assert!(Arc::ptr_eq(&rows4[2], &rows5[1]));
}

#[test]
fn snapshot_icons_update_incrementally_and_fall_back_on_removal() {
    use std::sync::Arc;

    let dir = TempDir::new("snapshot-icons");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open state");

    let with_app = |id: &str, started_at: f64, app_id: &str, icon: Option<&str>| {
        let mut r = make_record(id, "https://example.test/", started_at, 0);
        r.application = Some(ApplicationInfo {
            id: Some(app_id.to_string()),
            name: Some("App".to_string()),
            kind: Some("application".to_string()),
            icon: icon.map(str::to_string),
            ..Default::default()
        });
        r
    };

    state
        .save_record(with_app(
            "old",
            100.0,
            "com.example.app",
            Some("data:image/png;base64,OLD"),
        ))
        .unwrap();
    let (rows1, icons1) = state.snapshot_rows_and_icons();
    assert_eq!(
        icons1.get("com.example.app").map(String::as_str),
        Some("data:image/png;base64,OLD")
    );
    assert!(
        rows1[0]
            .application
            .as_ref()
            .and_then(|a| a.icon.as_ref())
            .is_none(),
        "row application must omit inline icon"
    );

    // Newer record supersedes the app icon.
    state
        .save_record(with_app(
            "new",
            200.0,
            "com.example.app",
            Some("data:image/png;base64,NEW"),
        ))
        .unwrap();
    let (_, icons2) = state.snapshot_rows_and_icons();
    assert_eq!(
        icons2.get("com.example.app").map(String::as_str),
        Some("data:image/png;base64,NEW")
    );

    // Older-than-newest record does not change the winning icon and keeps the icons Arc.
    state
        .save_record(with_app(
            "mid",
            150.0,
            "com.example.app",
            Some("data:image/png;base64,MID"),
        ))
        .unwrap();
    let (_, icons3) = state.snapshot_rows_and_icons();
    assert_eq!(
        icons3.get("com.example.app").map(String::as_str),
        Some("data:image/png;base64,NEW")
    );
    assert!(Arc::ptr_eq(&icons2, &icons3));

    // Removing "new" falls back to "mid", then removing "mid" falls back to "old", then empty.
    state.delete_records(Some("new"), None).unwrap();
    let (_, icons4) = state.snapshot_rows_and_icons();
    assert_eq!(
        icons4.get("com.example.app").map(String::as_str),
        Some("data:image/png;base64,MID")
    );

    state.delete_records(Some("mid"), None).unwrap();
    let (_, icons5) = state.snapshot_rows_and_icons();
    assert_eq!(
        icons5.get("com.example.app").map(String::as_str),
        Some("data:image/png;base64,OLD")
    );

    state.delete_records(Some("old"), None).unwrap();
    let (_, icons6) = state.snapshot_rows_and_icons();
    assert!(!icons6.contains_key("com.example.app"));
}

#[test]
fn snapshot_config_caches_arcs_and_published_revision_tracks_changes() {
    use std::sync::Arc;

    let dir = TempDir::new("snapshot-config-cache");
    let mut state = EngineState::open(&dir.path, 47821, None).expect("open state");
    let published = state.published();
    assert_eq!(published.revision(), state.revision);

    let cfg1 = state.snapshot_config();

    // Record writes bump revision but leave all config Arcs shared.
    state
        .save_record(make_record("r1", "https://example.test/1", 100.0, 0))
        .unwrap();
    assert_eq!(published.revision(), state.revision);
    let cfg2 = state.snapshot_config();
    assert!(Arc::ptr_eq(&cfg1.settings, &cfg2.settings));
    assert!(Arc::ptr_eq(&cfg1.rules, &cfg2.rules));
    assert!(Arc::ptr_eq(&cfg1.folders, &cfg2.folders));
    assert!(Arc::ptr_eq(&cfg1.traffic_tools, &cfg2.traffic_tools));
    assert!(Arc::ptr_eq(&cfg1.scenarios, &cfg2.scenarios));
    assert!(Arc::ptr_eq(&cfg1.saved_filters, &cfg2.saved_filters));

    // Changing only scenarios replaces scenarios Arc and preserves the others.
    let scenario = streamglass_core::ScenarioConfig {
        id: "sc-1".into(),
        name: "Slow".into(),
        enabled: true,
        pattern: "*example.test*".into(),
        method: "*".into(),
        action: "http-error-once".into(),
        event_count: 1,
        delay_ms: 0,
        status_code: 503,
    };
    state.put_scenarios(vec![scenario]).unwrap();
    let cfg3 = state.snapshot_config();
    assert!(!Arc::ptr_eq(&cfg2.scenarios, &cfg3.scenarios));
    assert_eq!(cfg3.scenarios.len(), 1);
    assert!(Arc::ptr_eq(&cfg2.settings, &cfg3.settings));
    assert!(Arc::ptr_eq(&cfg2.rules, &cfg3.rules));
    assert!(Arc::ptr_eq(&cfg2.folders, &cfg3.folders));
    assert!(Arc::ptr_eq(&cfg2.traffic_tools, &cfg3.traffic_tools));
    assert!(Arc::ptr_eq(&cfg2.saved_filters, &cfg3.saved_filters));

    // Creating a folder replaces folders Arc and preserves the others.
    state
        .create_folder(FolderMutation {
            name: Some("Auth".into()),
            kind: Some("breakpoints".into()),
            ..Default::default()
        })
        .unwrap();
    let cfg4 = state.snapshot_config();
    assert!(!Arc::ptr_eq(&cfg3.folders, &cfg4.folders));
    assert_eq!(cfg4.folders.len(), 1);
    assert!(Arc::ptr_eq(&cfg3.settings, &cfg4.settings));
    assert!(Arc::ptr_eq(&cfg3.scenarios, &cfg4.scenarios));
    assert!(Arc::ptr_eq(&cfg3.traffic_tools, &cfg4.traffic_tools));
    assert!(Arc::ptr_eq(&cfg3.saved_filters, &cfg4.saved_filters));

    // Updating settings replaces settings Arc and preserves the others.
    state
        .update_settings(
            SettingsUpdate {
                capture_paused: Some(true),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    let cfg5 = state.snapshot_config();
    assert!(!Arc::ptr_eq(&cfg4.settings, &cfg5.settings));
    assert!(cfg5.settings.settings.capture_paused);
    assert!(Arc::ptr_eq(&cfg4.rules, &cfg5.rules));
    assert!(Arc::ptr_eq(&cfg4.folders, &cfg5.folders));
    assert!(Arc::ptr_eq(&cfg4.scenarios, &cfg5.scenarios));
    assert!(Arc::ptr_eq(&cfg4.traffic_tools, &cfg5.traffic_tools));
    assert!(Arc::ptr_eq(&cfg4.saved_filters, &cfg5.saved_filters));
}

#[test]
fn request_numbers_reset_on_delete_clear_and_reopen() {
    let dir = TempDir::new("request-numbers");
    let seq = |state: &EngineState, id: &str| state.records.get(id).and_then(|rec| rec.seq);
    {
        let mut state = EngineState::open(&dir.path, 47821, None).expect("open state");
        for (n, id) in ["a", "b", "c"].into_iter().enumerate() {
            let url = format!("https://example.test/{id}");
            state
                .save_record(make_record(id, &url, 100.0 + n as f64, 0))
                .expect("save");
        }
        assert_eq!(
            [seq(&state, "a"), seq(&state, "b"), seq(&state, "c")],
            [Some(1), Some(2), Some(3)]
        );

        // A writer saving its own copy without a number keeps the stored one.
        let mut update = make_record("b", "https://example.test/b", 101.0, 0);
        update.state = "complete".into();
        state.save_record(update).expect("update");
        assert_eq!(seq(&state, "b"), Some(2));

        // Deleting the newest capture keeps remaining numbers and continues from the next one.
        state.delete_records(Some("c"), None).expect("delete c");
        state
            .save_record(make_record("d", "https://example.test/d", 103.0, 0))
            .expect("save d");
        assert_eq!(
            [seq(&state, "a"), seq(&state, "b"), seq(&state, "d")],
            [Some(1), Some(2), Some(3)]
        );

        // Deleting an older capture renumbers the remaining captures sequentially from 1.
        state.delete_records(Some("a"), None).expect("delete a");
        assert_eq!([seq(&state, "b"), seq(&state, "d")], [Some(1), Some(2)]);
        state
            .save_record(make_record("e", "https://example.test/e", 104.0, 0))
            .expect("save e");
        assert_eq!(seq(&state, "e"), Some(3));

        // Save a capture with a higher stored number to verify reopen and Clear All reset it.
        let mut saved = make_record("saved", "https://example.test/saved", 105.0, 0);
        saved.saved = Some(true);
        saved.seq = Some(123);
        state.save_record(saved).expect("save saved");
    }

    // Reopening resets numbering sequentially from 1 rather than keeping stale stored numbers.
    let mut state = EngineState::open(&dir.path, 47821, None).expect("reopen state");
    assert_eq!(
        [seq(&state, "b"), seq(&state, "d"), seq(&state, "e")],
        [Some(1), Some(2), Some(3)]
    );
    assert_eq!(seq(&state, "saved"), Some(4));

    // Clear all (keeping saved/pinned captures) resets the remaining saved capture to 1.
    state.clear_unpinned_captures().expect("clear unpinned");
    assert_eq!(seq(&state, "saved"), Some(1));
    state
        .save_record(make_record("f", "https://example.test/f", 106.0, 0))
        .expect("save f");
    assert_eq!(seq(&state, "f"), Some(2));

    // Discarding every capture starts again at 1.
    state.discard_captures().expect("discard");
    state
        .save_record(make_record("g", "https://example.test/g", 107.0, 0))
        .expect("save g");
    assert_eq!(seq(&state, "g"), Some(1));
}

#[test]
fn snapshot_rows_track_random_saves_moves_deletes_and_window_evictions() {
    use std::sync::Arc;

    let mut state = EngineState::open_in_memory(47821).expect("open state");
    state.set_retention_limits(RetentionLimits {
        limited_records: 9,
        limited_bytes: MAX_LIMITED_BYTES,
        inspected_records: 5,
    });
    let mut x = 0xD1B5_4A32_D192_ED03u64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let mut kept: Option<Arc<Vec<Arc<streamglass_core::StateRow>>>> = None;
    for step in 0..300u32 {
        // Several changes per window; most records are added and evicted before the snapshot.
        for _ in 0..(next() % 12) {
            let n = next() % 40;
            let id = format!("s{n:02}");
            let mut rec = make_record(
                &id,
                &format!("https://example.test/{id}"),
                (next() % 25) as f64,
                0,
            );
            if next() % 3 == 0 {
                rec.ssl_inspected = Some(true);
            }
            state.save_record(rec).unwrap();
            if next() % 7 == 0 {
                state.delete_records(Some(&id), None).unwrap();
            }
        }
        let (rows, _) = state.snapshot_rows_and_icons();
        let mut expected: Vec<(f64, String)> = state
            .records
            .values()
            .map(|r| (r.started_at, r.id.clone()))
            .collect();
        expected.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let got: Vec<(f64, String)> = rows.iter().map(|r| (r.started_at, r.id.clone())).collect();
        assert_eq!(got, expected, "rows @{step}");
        for row in rows.iter() {
            let rec = &state.records[&row.id];
            assert_eq!(row.url, rec.url, "row content @{step}");
        }
        kept = Some(rows);
    }
    assert!(kept.is_some());
}
