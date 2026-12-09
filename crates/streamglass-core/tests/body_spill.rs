use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;

use flate2::Compression;
use flate2::write::GzEncoder;
use streamglass_core::{
    BODIES_SUBDIR, BodySide, CaptureRecord, EngineState, HttpMessage, MAX_PREVIEW, RetentionLimits,
    SearchMode, SearchScope, SseEvent, Storage, export_record_data_with_bodies, probe_spill_file,
    resolve_spill_path, spill_body_filename, spill_events_filename, write_body_file,
    write_export_all_v1_json_with_bodies,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "streamglass-core-spill-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(raw).unwrap();
    enc.finish().unwrap()
}

fn spilled_record(
    state: &EngineState,
    id: &str,
    started_at: f64,
    wire_bytes: &[u8],
    encoding: Option<&str>,
) -> CaptureRecord {
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if let Some(enc) = encoding {
        headers.push(("Content-Encoding".to_string(), enc.to_string()));
    }
    let rel = write_body_file(state.bodies_dir(), id, BodySide::Response, wire_bytes).unwrap();
    let path = resolve_spill_path(state.bodies_dir(), &rel).unwrap();
    let probe = probe_spill_file(&path, encoding.unwrap_or(""), MAX_PREVIEW).unwrap();
    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        method: "POST".to_string(),
        url: format!("https://api.example.com/items/{id}"),
        host: Some("api.example.com".to_string()),
        port: Some(443),
        device: "127.0.0.1".to_string(),
        started_at,
        state: "complete".to_string(),
        status_code: Some(200),
        request: Some(HttpMessage {
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: r#"{"query":"test"}"#.into(),
            url: Some(format!("https://api.example.com/items/{id}")),
            method: Some("POST".into()),
            ..Default::default()
        }),
        response: Some(HttpMessage {
            headers,
            status_code: Some(200),
            size: probe.decoded_size,
            encoded_size: Some(wire_bytes.len() as u64),
            body_stored: Some(true),
            body_file: Some(rel),
            body_bytes: Some(wire_bytes.len() as u64),
            body_preview: Some(probe.preview_text),
            body_preview_bytes: Some(probe.preview_bytes),
            body_preview_encoding: Some(probe.preview_encoding),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn spill_lifecycle_delete_eviction_sessions_and_orphan_cleanup() {
    let dir = TempDir::new("lifecycle");
    let mut state = EngineState::open(&dir.0, 47821, None).expect("open state");

    // 1) Identity & gzip spilled responses lazy-load full decoded bytes.
    let plain_payload = format!("{{\"items\":\"{}\"}}", "A".repeat(128 * 1024));
    let gzip_plain = format!("{{\"compressed\":\"{}\"}}", "B".repeat(256 * 1024));
    let gzip_wire = gzip_bytes(gzip_plain.as_bytes());

    let rec_plain = spilled_record(&state, "rec-plain", 1.0, plain_payload.as_bytes(), None);
    let rec_gzip = spilled_record(&state, "rec-gzip", 2.0, &gzip_wire, Some("gzip"));
    state.save_record(rec_plain.clone()).unwrap();
    state.save_record(rec_gzip.clone()).unwrap();

    let loaded_plain = state
        .load_full_body("rec-plain", BodySide::Response)
        .unwrap();
    assert_eq!(loaded_plain.as_ref(), plain_payload.as_bytes());

    let loaded_gzip = state
        .load_full_body("rec-gzip", BodySide::Response)
        .unwrap();
    assert_eq!(loaded_gzip.as_ref(), gzip_plain.as_bytes());

    // Ranged raw read works on the wire file.
    let slice = state
        .read_raw_body_range("rec-plain", BodySide::Response, 0, 16)
        .unwrap();
    assert_eq!(slice.as_ref(), &plain_payload.as_bytes()[..16]);

    // Export hydrates full spilled body cleanly.
    let exported = export_record_data_with_bodies(
        state.records.get("rec-gzip").unwrap(),
        "response",
        false,
        Some(state.bodies_dir()),
    )
    .unwrap();
    assert!(exported.text.contains(&"B".repeat(1024)));

    // Export All hydrates full spilled bodies cleanly.
    let mut export_all_buf = Vec::new();
    let refs: Vec<&CaptureRecord> = state.records.values().collect();
    write_export_all_v1_json_with_bodies(&refs, Some(state.bodies_dir()), &mut export_all_buf)
        .unwrap();
    let export_all_str = String::from_utf8(export_all_buf).unwrap();
    assert!(export_all_str.contains(&"B".repeat(1024)));

    // Search matches preview text and marks search incomplete (retained text only).
    let search = state
        .search_with_scope(
            SearchScope::ResponseBody,
            "compressed",
            SearchMode::Contains,
            &[],
        )
        .unwrap();
    assert_eq!(search.ids, vec!["rec-gzip".to_string()]);
    assert!(search.incomplete);
    assert!(search.warning.is_some());

    // 2) Saving a session copies spill files to bodies/sessions/<id>/ and survives live delete.
    let saved_records: Vec<CaptureRecord> = state.records.values().cloned().collect();
    let session_meta = state
        .storage
        .save_session("spilled-snap", &saved_records)
        .unwrap();
    let session_dir = state.bodies_dir().join("sessions").join(&session_meta.id);
    assert!(
        session_dir
            .join(spill_body_filename("rec-plain", BodySide::Response))
            .exists()
    );
    assert!(
        session_dir
            .join(spill_body_filename("rec-gzip", BodySide::Response))
            .exists()
    );

    // 3) Deleting a single capture removes its live spill file but leaves the session copy.
    let plain_live_path = state
        .bodies_dir()
        .join(spill_body_filename("rec-plain", BodySide::Response));
    assert!(plain_live_path.exists());
    state.delete_records(Some("rec-plain"), None).unwrap();
    assert!(
        !plain_live_path.exists(),
        "deleting capture must remove spill file"
    );
    assert!(
        session_dir
            .join(spill_body_filename("rec-plain", BodySide::Response))
            .exists(),
        "saved session spill copy must survive live capture delete"
    );

    // 4) Retention eviction removes evicted record's spill file.
    state.set_retention_limits(RetentionLimits {
        limited_records: 1,
        limited_bytes: 256 * 1024 * 1024,
        inspected_records: 1,
    });
    let rec_newer = spilled_record(&state, "rec-newer", 3.0, b"{\"newer\":true}", None);
    let gzip_live_path = state
        .bodies_dir()
        .join(spill_body_filename("rec-gzip", BodySide::Response));
    assert!(gzip_live_path.exists());
    state.save_record(rec_newer).unwrap();
    assert!(
        !gzip_live_path.exists(),
        "retention eviction must remove evicted record's spill file"
    );

    // 5) Deleting the saved session removes its session spill directory.
    state.storage.delete_session(&session_meta.id).unwrap();
    assert!(!session_dir.exists());

    // 6) Startup orphan cleanup removes unreferenced files & stale session dirs while keeping live.
    let bodies_dir = dir.0.join(BODIES_SUBDIR);
    let orphan_file = bodies_dir.join("orphan-flow.resp");
    std::fs::write(&orphan_file, b"stale").unwrap();
    let orphan_session_dir = bodies_dir.join("sessions").join("dead-session-id");
    std::fs::create_dir_all(&orphan_session_dir).unwrap();
    std::fs::write(orphan_session_dir.join("old.resp"), b"stale").unwrap();
    let live_newer_path = bodies_dir.join(spill_body_filename("rec-newer", BodySide::Response));
    assert!(live_newer_path.exists());

    drop(state);

    // Reopening runs startup orphan cleanup automatically.
    let reopened = EngineState::open(&dir.0, 47821, None).expect("reopen");
    assert!(
        !orphan_file.exists(),
        "orphan body file must be removed on startup"
    );
    assert!(
        !orphan_session_dir.exists(),
        "orphan session dir must be removed on startup"
    );
    assert!(
        live_newer_path.exists(),
        "live record spill file must remain after startup"
    );
    assert!(reopened.records.contains_key("rec-newer"));
}

#[test]
fn untrusted_session_import_strips_local_spill_references() {
    let dir = TempDir::new("import-strip");
    let mut storage = Storage::open(&dir.0).unwrap();
    let archive = concat!(
        "{\"format\":\"streamglass-session\",\"version\":2,\"name\":\"untrusted\",\"recordCount\":1}\n",
        "{\"id\":\"r1\",\"url\":\"https://api.example.com/a\",\"method\":\"GET\",\"device\":\"127.0.0.1\",\"startedAt\":1.0,\"state\":\"complete\",\"eventsFile\":\"../../etc/passwd\",\"response\":{\"headers\":[],\"body\":\"\",\"bodyBase64\":\"\",\"statusCode\":200,\"bodyStored\":true,\"bodyFile\":\"../secret.resp\"}}\n"
    );
    let mut cursor = std::io::Cursor::new(archive.as_bytes());
    let meta = storage.import_session_v2_ndjson(&mut cursor).unwrap();
    let val = storage.load_session_record(&meta.id, "r1").unwrap();
    assert!(val.get("eventsFile").is_none());
    let resp = val.get("response").unwrap();
    assert!(resp.get("bodyFile").is_none());
    assert!(resp.get("bodyStored").is_none());
    assert_eq!(
        resp.get("bodyUnavailable").and_then(|v| v.as_bool()),
        Some(true)
    );
}

#[test]
fn spilled_sse_events_page_and_lookup_work() {
    let dir = TempDir::new("sse-spill");
    let mut state = EngineState::open(&dir.0, 47821, None).unwrap();
    let ev_rel = spill_events_filename("sse-1");
    let ev_path = resolve_spill_path(state.bodies_dir(), &ev_rel).unwrap();
    std::fs::create_dir_all(state.bodies_dir()).unwrap();
    let mut f = std::fs::File::create(&ev_path).unwrap();
    for seq in 3..=6u64 {
        let ev = SseEvent {
            sequence: seq,
            event: Some("delta".into()),
            data: Some(format!("spilled-{seq}")),
            ..Default::default()
        };
        writeln!(f, "{}", serde_json::to_string(&ev).unwrap()).unwrap();
    }
    drop(f);

    let rec = CaptureRecord {
        id: "sse-1".into(),
        kind: "request".into(),
        method: "GET".into(),
        url: "https://api.example.com/stream".into(),
        device: "127.0.0.1".into(),
        started_at: 1.0,
        state: "complete".into(),
        is_sse: Some(true),
        event_count: 6,
        events: vec![
            SseEvent {
                sequence: 1,
                data: Some("mem-1".into()),
                ..Default::default()
            },
            SseEvent {
                sequence: 2,
                data: Some("mem-2".into()),
                ..Default::default()
            },
        ],
        events_file: Some(ev_rel),
        spilled_event_count: Some(4),
        ..Default::default()
    };
    state.save_record(rec).unwrap();

    let (page1, more1) = state.load_events_page("sse-1", 0, 3).unwrap();
    assert!(more1);
    assert_eq!(
        page1.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    let (page2, more2) = state.load_events_page("sse-1", 3, 10).unwrap();
    assert!(!more2);
    assert_eq!(
        page2.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![4, 5, 6]
    );

    let single = state.load_event("sse-1", 5).unwrap().unwrap();
    assert_eq!(single.data.as_deref(), Some("spilled-5"));

    let all = state.load_all_events("sse-1").unwrap();
    assert_eq!(all.len(), 6);
    let unique: HashSet<u64> = all.iter().map(|e| e.sequence).collect();
    assert_eq!(unique.len(), 6);
}
