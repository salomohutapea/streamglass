use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_core::{
    BodySide, CaptureRecord, EngineState, HttpMessage, MAX_PREVIEW, SseEvent, probe_spill_file,
    resolve_spill_path, spill_events_filename, write_body_file,
};
use streamglass_mcp::{
    ApprovalBroker, DenyAllApprovalBroker, McpContext, ToolCallExtra, ToolRegistry,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "streamglass-mcp-spill-{label}-{}",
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

/// Minimal RFC 1952 gzip encoder using RFC 1951 uncompressed (stored) blocks
/// so this test needs no extra dev-dependencies.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    // Gzip header: ID1, ID2, CM=8 (deflate), FLG=0, MTIME=0, XFL=0, OS=255
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    let mut offset = 0usize;
    loop {
        let remaining = data.len() - offset;
        let chunk_len = remaining.min(65535);
        let is_final = offset + chunk_len == data.len();
        out.push(if is_final { 0x01 } else { 0x00 });
        let len = chunk_len as u16;
        let nlen = !len;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&data[offset..offset + chunk_len]);
        offset += chunk_len;
        if is_final {
            break;
        }
    }
    // CRC32 (IEEE 802.3)
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    crc = !crc;
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn make_mcp_harness(dir: &TempDir) -> (ToolRegistry, McpContext) {
    let engine = EngineState::open(&dir.0, 47821, None).unwrap();
    let state = Arc::new(Mutex::new(engine));
    let approvals: Arc<dyn ApprovalBroker> = Arc::new(DenyAllApprovalBroker);
    let reg = ToolRegistry::build(false);
    let ctx = McpContext::new(state, None, None, approvals);
    (reg, ctx)
}

async fn call_json(reg: &ToolRegistry, ctx: &McpContext, name: &str, args: Value) -> Value {
    let out = reg
        .call(ctx, name, args, ToolCallExtra::default())
        .await
        .expect("mcp tool call");
    assert_ne!(
        out.is_error,
        Some(true),
        "tool {name} returned error: {:?}",
        out.content
    );
    let text = out.content.first().map(|c| c.text.as_str()).unwrap_or("");
    serde_json::from_str(text).expect("valid tool JSON response")
}

#[tokio::test]
async fn mcp_get_capture_paginates_full_spilled_gzip_body_and_spilled_sse_events() {
    let dir = TempDir::new("pagination");
    let (reg, ctx) = make_mcp_harness(&dir);

    // 1) Spilled gzipped response (~96 KiB decoded -> multiple 32 KiB MCP pages)
    let full_json = format!(
        "{{\"host\":\"api.example.com\",\"marker\":\"TAIL_END_TOKEN\",\"pad\":\"{}\"}}",
        "Z".repeat(96 * 1024)
    );
    let gz_wire = gzip_stored(full_json.as_bytes());

    {
        let mut st = ctx.state.lock();
        let rel =
            write_body_file(st.bodies_dir(), "rec-spill", BodySide::Response, &gz_wire).unwrap();
        let path = resolve_spill_path(st.bodies_dir(), &rel).unwrap();
        let probe = probe_spill_file(&path, "gzip", MAX_PREVIEW).unwrap();
        let rec = CaptureRecord {
            id: "rec-spill".into(),
            kind: "request".into(),
            method: "GET".into(),
            url: "https://api.example.com/big".into(),
            device: "127.0.0.1".into(),
            started_at: 1.0,
            state: "complete".into(),
            status_code: Some(200),
            response: Some(HttpMessage {
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Content-Encoding".into(), "gzip".into()),
                ],
                status_code: Some(200),
                size: probe.decoded_size,
                encoded_size: Some(gz_wire.len() as u64),
                body_stored: Some(true),
                body_file: Some(rel),
                body_bytes: Some(gz_wire.len() as u64),
                body_preview: Some(probe.preview_text),
                body_preview_bytes: Some(probe.preview_bytes),
                body_preview_encoding: Some(probe.preview_encoding),
                ..Default::default()
            }),
            ..Default::default()
        };
        st.save_record(rec).unwrap();
    }

    // Page through `get_capture` section="response" until `nextOffset` is null.
    let mut assembled = String::new();
    let mut offset = 0usize;
    let mut pages = 0usize;
    loop {
        let res = call_json(
            &reg,
            &ctx,
            "get_capture",
            json!({
                "recordId": "rec-spill",
                "section": "response",
                "offset": offset,
                "maxChars": 32768
            }),
        )
        .await;
        let text = res.get("text").and_then(Value::as_str).unwrap();
        assembled.push_str(text);
        pages += 1;
        match res.get("nextOffset").and_then(Value::as_u64) {
            Some(next) => offset = next as usize,
            None => break,
        }
    }
    assert!(pages >= 3, "expected multiple pages over 96 KiB body");
    let parsed: Value = serde_json::from_str(&assembled).expect("valid concatenated JSON");
    assert_eq!(
        parsed.get("body").and_then(Value::as_str),
        Some(full_json.as_str())
    );
    assert_eq!(
        parsed.get("bodyStored").and_then(Value::as_bool),
        Some(true)
    );

    // Also verify `export_capture` hydrates the spilled response body.
    let exp = call_json(
        &reg,
        &ctx,
        "export_capture",
        json!({
            "recordId": "rec-spill",
            "format": "response",
            "offset": 0,
            "maxChars": 32768
        }),
    )
    .await;
    assert!(
        exp.get("totalChars").and_then(Value::as_u64).unwrap() > 90_000,
        "export_capture must cover the full hydrated body"
    );

    // 2) Spilled SSE events via `get_capture_events` and `get_event_content`.
    {
        let mut st = ctx.state.lock();
        let rel = spill_events_filename("sse-spill");
        std::fs::create_dir_all(st.bodies_dir()).unwrap();
        let path = resolve_spill_path(st.bodies_dir(), &rel).unwrap();
        let mut f = std::fs::File::create(&path).unwrap();
        for seq in 3..=5u64 {
            let ev = SseEvent {
                sequence: seq,
                event: Some("message".into()),
                data: Some(format!("disk-event-{seq}")),
                ..Default::default()
            };
            writeln!(f, "{}", serde_json::to_string(&ev).unwrap()).unwrap();
        }
        drop(f);
        let rec = CaptureRecord {
            id: "sse-spill".into(),
            kind: "request".into(),
            method: "GET".into(),
            url: "https://api.example.com/events".into(),
            device: "127.0.0.1".into(),
            started_at: 2.0,
            state: "complete".into(),
            is_sse: Some(true),
            event_count: 5,
            events: vec![
                SseEvent {
                    sequence: 1,
                    data: Some("mem-event-1".into()),
                    ..Default::default()
                },
                SseEvent {
                    sequence: 2,
                    data: Some("mem-event-2".into()),
                    ..Default::default()
                },
            ],
            events_file: Some(rel),
            spilled_event_count: Some(3),
            ..Default::default()
        };
        st.save_record(rec).unwrap();
    }

    let ev_page = call_json(
        &reg,
        &ctx,
        "get_capture_events",
        json!({ "recordId": "sse-spill", "afterSequence": 0, "limit": 10 }),
    )
    .await;
    assert_eq!(
        ev_page.get("retentionGap").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        ev_page.get("retainedEventCount").and_then(Value::as_u64),
        Some(5)
    );
    assert_eq!(
        ev_page
            .get("events")
            .and_then(Value::as_array)
            .unwrap()
            .len(),
        5
    );

    let single = call_json(
        &reg,
        &ctx,
        "get_event_content",
        json!({ "recordId": "sse-spill", "sequence": 4 }),
    )
    .await;
    let ev_json: Value = serde_json::from_str(single.get("text").and_then(Value::as_str).unwrap())
        .expect("valid event JSON");
    assert_eq!(
        ev_json.get("data").and_then(Value::as_str),
        Some("disk-event-4")
    );
}
