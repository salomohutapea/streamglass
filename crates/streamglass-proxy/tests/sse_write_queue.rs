use std::collections::HashMap;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use streamglass_core::{
    CaptureRecord, EngineState, HttpMessage, MAX_CAPTURE, MAX_EVENT, SseDiagnostics, SseEvent,
    SseParser, SseStatus,
};
use streamglass_proxy::sse_stream::{FinalizeSseRawParams, IncrementalSseDecoder};
use streamglass_proxy::{ProxyEvent, RecordWriteQueue, SharedProxyState};
use tokio::sync::broadcast;

fn make_streaming_record(id: &str, started_at: f64) -> CaptureRecord {
    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        url: format!("https://sse.example.test/{id}"),
        method: "GET".to_string(),
        started_at,
        state: "streaming".to_string(),
        is_sse: Some(true),
        response: Some(HttpMessage {
            status_code: Some(200),
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn make_sse_event(seq: u64, data: String) -> SseEvent {
    SseEvent {
        event: Some("message".to_string()),
        data: Some(data.clone()),
        id: Some(seq.to_string()),
        retry: None,
        raw: Some(format!("id: {seq}\ndata: {data}\n\n")),
        raw_base64: None,
        dispatch: Some(true),
        sequence: seq,
        received_at: Some(1_792_000_000.0 + seq as f64 * 0.01),
        gap_ms: Some(10.0),
        forwarded: Some(true),
        forwarded_at: None,
        processed_at: None,
        timing_deferred: None,
        extra: Default::default(),
    }
}

#[tokio::test]
async fn fifty_interleaved_streams_capture_exact_order_and_counts() {
    const STREAMS: usize = 50;
    const EVENTS_PER_STREAM: usize = 20;

    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, _events_rx) = broadcast::channel::<ProxyEvent>(4096);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    for s in 0..STREAMS {
        let id = format!("stream-{s:02}");
        wq.save_record(make_streaming_record(&id, 1_792_000_000.0 + s as f64));
    }
    wq.flush().await;

    // Interleave round-robin so consecutive commands never target the same stream.
    for seq in 1..=EVENTS_PER_STREAM as u64 {
        for s in 0..STREAMS {
            let id = format!("stream-{s:02}");
            let data = format!("stream-{s:02}-ev-{seq}");
            wq.append_sse_event(
                id,
                Some(make_sse_event(seq, data)),
                seq,
                SseDiagnostics {
                    event_count: seq,
                    ..Default::default()
                },
                None,
            );
        }
    }

    for s in 0..STREAMS {
        let id = format!("stream-{s:02}");
        wq.finalize_sse(
            id,
            "complete".to_string(),
            Some(200),
            None,
            None,
            None,
            None,
            Some(SseDiagnostics {
                event_count: EVENTS_PER_STREAM as u64,
                ..Default::default()
            }),
            1_792_000_100.0,
        );
    }
    wq.flush().await;

    let mut guard = shared.lock();
    for s in 0..STREAMS {
        let id = format!("stream-{s:02}");
        let rec = guard
            .records
            .get(&id)
            .unwrap_or_else(|| panic!("missing record {id}"));
        assert_eq!(rec.state, "complete", "record {id} state");
        assert_eq!(
            rec.event_count, EVENTS_PER_STREAM as u64,
            "record {id} event_count"
        );
        assert_eq!(
            rec.events.len(),
            EVENTS_PER_STREAM,
            "record {id} events len"
        );
        for (idx, ev) in rec.events.iter().enumerate() {
            let seq = (idx + 1) as u64;
            assert_eq!(ev.sequence, seq, "record {id} seq mismatch at {idx}");
            assert_eq!(
                ev.data.as_deref(),
                Some(format!("stream-{s:02}-ev-{seq}").as_str()),
                "record {id} data mismatch at {idx}"
            );
        }
    }

    // Verify SQLite write-behind also persisted every event in exact order.
    guard.storage.flush();
    let loaded = guard.storage.load_live_captures().expect("load captures");
    assert_eq!(loaded.records.len(), STREAMS);
    for rec in loaded.records {
        assert_eq!(rec.events.len(), EVENTS_PER_STREAM);
        for (idx, ev) in rec.events.iter().enumerate() {
            let seq = (idx + 1) as u64;
            assert_eq!(ev.sequence, seq);
            assert_eq!(
                ev.data.as_deref(),
                Some(format!("{}-ev-{seq}", rec.id).as_str())
            );
        }
    }
}

#[tokio::test]
async fn save_record_barrier_in_middle_of_appends_preserves_order() {
    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, _events_rx) = broadcast::channel::<ProxyEvent>(256);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    wq.save_record(make_streaming_record("rec-x", 1_792_000_001.0));
    wq.save_record(make_streaming_record("rec-y", 1_792_000_002.0));
    wq.flush().await;

    // Enqueue a single burst containing:
    //   append(x, 1), append(y, 1), append(x, 2),
    //   SaveRecord(x barrier with replacement event),
    //   append(x, 3), append(y, 2), flush.
    // The barrier must split rec-x's coalescing so events 1 & 2 happen before
    // the replacement SaveRecord, and event 3 appends after it, while rec-y's
    // appends coalesce cleanly across rec-x's barrier.
    wq.append_sse_event(
        "rec-x".to_string(),
        Some(make_sse_event(1, "x-before-1".to_string())),
        1,
        SseDiagnostics {
            event_count: 1,
            ..Default::default()
        },
        None,
    );
    wq.append_sse_event(
        "rec-y".to_string(),
        Some(make_sse_event(1, "y-1".to_string())),
        1,
        SseDiagnostics {
            event_count: 1,
            ..Default::default()
        },
        None,
    );
    wq.append_sse_event(
        "rec-x".to_string(),
        Some(make_sse_event(2, "x-before-2".to_string())),
        2,
        SseDiagnostics {
            event_count: 2,
            ..Default::default()
        },
        None,
    );

    let mut barrier_rec = make_streaming_record("rec-x", 1_792_000_001.0);
    barrier_rec.error = Some("barrier-marker".to_string());
    barrier_rec.event_count = 1;
    barrier_rec.events = vec![make_sse_event(10, "x-barrier".to_string())];
    wq.save_record(barrier_rec);

    wq.append_sse_event(
        "rec-x".to_string(),
        Some(make_sse_event(11, "x-after-3".to_string())),
        2,
        SseDiagnostics {
            event_count: 2,
            ..Default::default()
        },
        None,
    );
    wq.append_sse_event(
        "rec-y".to_string(),
        Some(make_sse_event(2, "y-2".to_string())),
        2,
        SseDiagnostics {
            event_count: 2,
            ..Default::default()
        },
        None,
    );
    wq.flush().await;

    let guard = shared.lock();
    let rec_x = guard.records.get("rec-x").expect("rec-x present");
    assert_eq!(rec_x.error.as_deref(), Some("barrier-marker"));
    assert_eq!(rec_x.event_count, 2);
    let x_data: Vec<Option<&str>> = rec_x.events.iter().map(|e| e.data.as_deref()).collect();
    assert_eq!(x_data, vec![Some("x-barrier"), Some("x-after-3")]);

    let rec_y = guard.records.get("rec-y").expect("rec-y present");
    assert_eq!(rec_y.event_count, 2);
    let y_data: Vec<Option<&str>> = rec_y.events.iter().map(|e| e.data.as_deref()).collect();
    assert_eq!(y_data, vec![Some("y-1"), Some("y-2")]);
}

#[tokio::test]
async fn storage_limit_warning_fallback_truncates_and_preserves_prior_events() {
    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, _events_rx) = broadcast::channel::<ProxyEvent>(256);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    wq.save_record(make_streaming_record("sse-limit", 1_792_000_000.0));
    wq.append_sse_event(
        "sse-limit".to_string(),
        Some(make_sse_event(1, "keep-1".to_string())),
        1,
        SseDiagnostics {
            event_count: 1,
            ..Default::default()
        },
        None,
    );
    wq.append_sse_event(
        "sse-limit".to_string(),
        Some(make_sse_event(2, "keep-2".to_string())),
        2,
        SseDiagnostics {
            event_count: 2,
            ..Default::default()
        },
        None,
    );
    wq.flush().await;

    // Exceed MAX_CAPTURE (32 MiB) across a coalesced batch of events so
    // `try_save_record` hits `CoreError::Validation` and falls back to `prev_len`.
    let oversized_chunk = "z".repeat((MAX_CAPTURE / 2) + 1024);
    wq.append_sse_event(
        "sse-limit".to_string(),
        Some(make_sse_event(3, oversized_chunk.clone())),
        3,
        SseDiagnostics {
            event_count: 3,
            ..Default::default()
        },
        None,
    );
    wq.append_sse_event(
        "sse-limit".to_string(),
        Some(make_sse_event(4, oversized_chunk)),
        4,
        SseDiagnostics {
            event_count: 4,
            ..Default::default()
        },
        None,
    );
    wq.flush().await;

    {
        let guard = shared.lock();
        let rec = guard.records.get("sse-limit").expect("sse-limit present");
        assert_eq!(rec.event_count, 4);
        assert_eq!(
            rec.events.len(),
            2,
            "inline events must stay bounded at prev_len"
        );
        assert_eq!(rec.events[0].data.as_deref(), Some("keep-1"));
        assert_eq!(rec.events[1].data.as_deref(), Some("keep-2"));
        assert!(
            rec.events_file.is_some(),
            "overflow SSE events must spill to disk instead of dropping"
        );
        assert_eq!(rec.spilled_event_count, Some(2));
        assert_eq!(
            rec.capture_warning, None,
            "cleanly spilled SSE events should not carry a loss warning"
        );
        let all_events = guard.load_all_events("sse-limit").unwrap();
        assert_eq!(all_events.len(), 4);
        assert_eq!(all_events[2].sequence, 3);
        assert_eq!(all_events[3].sequence, 4);
    }

    // Also verify restore-on-final-failure: if the record's base payload itself
    // exceeds MAX_CAPTURE so even the truncated retry fails, existing events
    // must be restored intact rather than dropped.
    {
        let mut guard = shared.lock();
        let stored = guard.records.get_mut("sse-limit").unwrap();
        stored.request = Some(HttpMessage {
            body: "b".repeat(MAX_CAPTURE + 1024),
            ..Default::default()
        });
    }
    wq.append_sse_event(
        "sse-limit".to_string(),
        Some(make_sse_event(5, "should-not-stick".to_string())),
        5,
        SseDiagnostics {
            event_count: 5,
            ..Default::default()
        },
        None,
    );
    wq.flush().await;

    let guard = shared.lock();
    let rec = guard.records.get("sse-limit").expect("sse-limit present");
    assert_eq!(
        rec.events.len(),
        2,
        "prior events must be restored on failure"
    );
    assert_eq!(rec.events[0].data.as_deref(), Some("keep-1"));
    assert_eq!(rec.events[1].data.as_deref(), Some("keep-2"));
}

#[tokio::test]
async fn timed_batch_commits_promptly_without_explicit_flush() {
    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, mut events_rx) = broadcast::channel::<ProxyEvent>(64);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    wq.save_record(make_streaming_record("rec-timed", 1_792_000_000.0));
    wq.append_sse_event(
        "rec-timed".to_string(),
        Some(make_sse_event(1, "timed-ev-1".to_string())),
        1,
        SseDiagnostics {
            event_count: 1,
            ..Default::default()
        },
        None,
    );

    let committed = tokio::time::timeout(std::time::Duration::from_millis(250), async {
        loop {
            match events_rx.recv().await {
                Ok(ProxyEvent::RecordUpdated { id, .. }) if id == "rec-timed" => break,
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("events_rx closed"),
            }
        }
    })
    .await;
    assert!(
        committed.is_ok(),
        "timed coalesce window must commit promptly without explicit flush()"
    );

    let guard = shared.lock();
    let rec = guard.records.get("rec-timed").expect("rec-timed present");
    assert_eq!(rec.events.len(), 1);
    assert_eq!(rec.events[0].data.as_deref(), Some("timed-ev-1"));
}

#[tokio::test]
async fn batch_emits_bounded_record_updated_and_single_state_changed() {
    const RECORDS: usize = 5;
    const EVENTS_PER_RECORD: usize = 20;

    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, mut events_rx) = broadcast::channel::<ProxyEvent>(1024);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    for r in 0..RECORDS {
        wq.save_record(make_streaming_record(
            &format!("rec-{r}"),
            1_792_000_000.0 + r as f64,
        ));
    }
    wq.flush().await;

    while events_rx.try_recv().is_ok() {}

    // Send 100 interleaved appends + flush in one burst (< WRITE_BATCH_MAX_COMMANDS).
    for seq in 1..=EVENTS_PER_RECORD as u64 {
        for r in 0..RECORDS {
            wq.append_sse_event(
                format!("rec-{r}"),
                Some(make_sse_event(seq, format!("r{r}-e{seq}"))),
                seq,
                SseDiagnostics {
                    event_count: seq,
                    ..Default::default()
                },
                None,
            );
        }
    }
    wq.flush().await;

    let mut updated_counts: HashMap<String, usize> = HashMap::new();
    let mut state_changed_count = 0usize;
    while let Ok(ev) = events_rx.try_recv() {
        match ev {
            ProxyEvent::RecordUpdated { id, .. } => {
                *updated_counts.entry(id).or_default() += 1;
            }
            ProxyEvent::StateChanged { .. } => {
                state_changed_count += 1;
            }
            _ => {}
        }
    }

    assert_eq!(
        updated_counts.len(),
        RECORDS,
        "expected every record to emit RecordUpdated"
    );
    for (id, count) in &updated_counts {
        assert_eq!(
            *count, 1,
            "expected at most 1 RecordUpdated per batch for {id}, got {count}"
        );
    }
    assert_eq!(
        state_changed_count, 1,
        "expected exactly 1 StateChanged for the batch, got {state_changed_count}"
    );

    let guard = shared.lock();
    for r in 0..RECORDS {
        let rec = guard.records.get(&format!("rec-{r}")).unwrap();
        assert_eq!(rec.events.len(), EVENTS_PER_RECORD);
    }
}

#[tokio::test]
async fn fast_path_raw_chunks_parse_events_diagnostics_and_finalize_complete() {
    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, _events_rx) = broadcast::channel::<ProxyEvent>(256);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    let headers_at = 1_792_000_000.0;
    wq.save_record(make_streaming_record("fast-1", headers_at));
    let id: Arc<str> = Arc::from("fast-1");

    // Chunk 1: comment (non-dispatched), complete CRLF multi-line event, and start of event 2.
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&id),
        headers_at,
        Bytes::from_static(
            b": keepalive\r\n\r\nevent: token\r\nid: 1\r\nretry: 500\r\ndata: line1\r\ndata: line2\r\n\r\ndata: split-",
        ),
        headers_at + 0.05,
        false,
    );
    // Chunk 2: completes event 2 and starts event 3 ending with bare \r (completed on EOF).
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&id),
        headers_at,
        Bytes::from_static(b"two\n\ndata: tail\r\r"),
        headers_at + 0.15,
        true,
    );
    wq.finalize_sse_raw(FinalizeSseRawParams {
        record_id: "fast-1".to_string(),
        headers_at_s: headers_at,
        state: "complete".to_string(),
        status_code: Some(200),
        error: None,
        interruption_reason: None,
        response: None,
        timings: None,
        end_reason: SseStatus::ServerClosed.as_str().to_string(),
        passthrough: false,
        ended_at: headers_at + 0.25,
    });
    wq.flush().await;

    let guard = shared.lock();
    let rec = guard.records.get("fast-1").expect("fast-1 present");
    assert_eq!(rec.state, "complete");
    assert_eq!(rec.event_count, 3);
    assert_eq!(rec.events.len(), 3);
    assert_eq!(rec.capture_warning, None);

    assert_eq!(rec.events[0].sequence, 1);
    assert_eq!(rec.events[0].event.as_deref(), Some("token"));
    assert_eq!(rec.events[0].id.as_deref(), Some("1"));
    assert_eq!(rec.events[0].retry, Some(500));
    assert_eq!(rec.events[0].data.as_deref(), Some("line1\nline2"));
    assert_eq!(rec.events[0].timing_deferred, Some(false));
    assert!((rec.events[0].gap_ms.unwrap() - 50.0).abs() < 1e-3);

    assert_eq!(rec.events[1].sequence, 2);
    assert_eq!(rec.events[1].event.as_deref(), Some("message"));
    assert_eq!(rec.events[1].data.as_deref(), Some("split-two"));
    assert_eq!(rec.events[1].timing_deferred, Some(true));
    assert!((rec.events[1].gap_ms.unwrap() - 100.0).abs() < 1e-3);

    assert_eq!(rec.events[2].sequence, 3);
    assert_eq!(rec.events[2].data.as_deref(), Some("tail"));

    let diag = rec.sse_diagnostics.as_ref().expect("diagnostics present");
    assert_eq!(diag.headers_at, Some(headers_at));
    assert_eq!(diag.first_event_at, Some(headers_at + 0.05));
    assert_eq!(diag.last_event_at, Some(headers_at + 0.25));
    assert_eq!(diag.event_count, 3);
    assert_eq!(
        diag.end_reason.as_deref(),
        Some(SseStatus::ServerClosed.as_str())
    );
    let stats = diag.gap_stats.as_ref().expect("gap_stats present");
    assert_eq!(stats.count, 3);
    assert!(diag.event_bytes.unwrap_or(0) > 0);
}

#[tokio::test]
async fn fast_path_raw_chunks_handle_oversized_and_storage_limit_warnings() {
    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, _events_rx) = broadcast::channel::<ProxyEvent>(256);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    let t0 = 1_792_000_000.0;
    wq.save_record(make_streaming_record("fast-oversized", t0));
    wq.save_record(make_streaming_record("fast-storage", t0));

    // Oversized event (> 8 MiB) preceded by one valid event in the same chunk.
    let mut oversized_chunk = b"event: context\ndata: ok\n\ndata: ".to_vec();
    oversized_chunk.extend(vec![b'x'; MAX_EVENT + 1]);
    oversized_chunk.extend_from_slice(b"\n\n");
    let oversized_id: Arc<str> = Arc::from("fast-oversized");
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&oversized_id),
        t0,
        Bytes::from(oversized_chunk),
        t0 + 0.1,
        false,
    );
    // Subsequent chunk after parser disabled should be safely ignored.
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&oversized_id),
        t0,
        Bytes::from_static(b"data: after\n\n"),
        t0 + 0.2,
        false,
    );

    // Storage limit (> MAX_CAPTURE / 2 = 16 MiB): three 6 MiB events -> keep first 2, warn on 3rd.
    let six_mib_event = {
        let mut v = b"data: ".to_vec();
        v.extend(vec![b'a'; 6 * 1024 * 1024]);
        v.extend_from_slice(b"\n\n");
        Bytes::from(v)
    };
    let storage_id: Arc<str> = Arc::from("fast-storage");
    for idx in 1..=3u64 {
        wq.enqueue_sse_raw_chunk(
            Arc::clone(&storage_id),
            t0,
            six_mib_event.clone(),
            t0 + idx as f64 * 0.1,
            false,
        );
    }
    wq.flush().await;

    let guard = shared.lock();
    let rec_over = guard
        .records
        .get("fast-oversized")
        .expect("fast-oversized present");
    assert_eq!(rec_over.event_count, 1);
    assert!(rec_over.events.is_empty());
    assert_eq!(
        rec_over.capture_warning.as_deref(),
        Some(
            "SSE event exceeds 8 MiB; remaining stream forwarded without event capture or editing."
        )
    );

    let rec_store = guard
        .records
        .get("fast-storage")
        .expect("fast-storage present");
    assert_eq!(rec_store.event_count, 3);
    assert_eq!(rec_store.events.len(), 2);
    assert_eq!(rec_store.spilled_event_count, Some(1));
    assert!(rec_store.events_file.is_some());
    assert_eq!(rec_store.capture_warning, None);
    let all_store = guard
        .load_all_events("fast-storage")
        .expect("load all events including spilled");
    assert_eq!(all_store.len(), 3);
    assert_eq!(all_store[2].sequence, 3);
}

#[tokio::test]
async fn mid_stream_take_sse_parser_state_preserves_partial_buffer_sequence_and_diagnostics() {
    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, _events_rx) = broadcast::channel::<ProxyEvent>(256);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    let t0 = 1_792_000_000.0;
    wq.save_record(make_streaming_record("handoff-1", t0));
    let id: Arc<str> = Arc::from("handoff-1");

    // Event 1 complete + 9-byte partial prefix of Event 2.
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&id),
        t0,
        Bytes::from_static(b"event: first\ndata: one\n\ndata: par"),
        t0 + 0.1,
        false,
    );

    // Take parser state mid-stream (must flush prior chunks without waiting for 20 ms window).
    let mut state = wq
        .take_sse_parser_state("handoff-1".to_string(), t0)
        .await
        .expect("parser state reply");

    // EngineState must already have event 1 committed before TakeSseParserState resolves.
    {
        let guard = shared.lock();
        let rec = guard.records.get("handoff-1").expect("handoff-1 present");
        assert_eq!(rec.event_count, 1);
        assert_eq!(rec.events.len(), 1);
        assert_eq!(rec.events[0].data.as_deref(), Some("one"));
    }

    assert_eq!(state.sequence, 1);
    assert_eq!(state.diagnostics.event_count, 1);
    let parser = state.parser.as_mut().expect("parser active");
    let already_forwarded = parser.buffered_len();
    assert_eq!(already_forwarded, b"data: par".len());

    // Continue feeding the remaining bytes into the handed-off parser: zero drops or duplicates.
    let next_events = parser
        .feed(b"tial\n\ndata: three\n\n", false)
        .expect("feed remaining bytes");
    assert_eq!(next_events.len(), 2);
    assert_eq!(next_events[0].data.as_deref(), Some("partial"));
    assert_eq!(&next_events[0].raw_bytes[already_forwarded..], b"tial\n\n");
    assert_eq!(next_events[1].data.as_deref(), Some("three"));
    assert_eq!(next_events[1].raw_bytes, b"data: three\n\n");

    // Dropped receiver safety: dropping the reply receiver must preserve raw_streams diagnostics
    // for a subsequent FinalizeSseRaw (e.g., client disconnect during transition).
    wq.save_record(make_streaming_record("handoff-drop", t0));
    let drop_id: Arc<str> = Arc::from("handoff-drop");
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&drop_id),
        t0,
        Bytes::from_static(b"data: kept\n\n"),
        t0 + 0.1,
        false,
    );
    let rx = wq.take_sse_parser_state("handoff-drop".to_string(), t0);
    drop(rx);
    wq.finalize_sse_raw(FinalizeSseRawParams {
        record_id: "handoff-drop".to_string(),
        headers_at_s: t0,
        state: "error".to_string(),
        status_code: Some(200),
        error: Some("Client disconnected".to_string()),
        interruption_reason: None,
        response: None,
        timings: None,
        end_reason: SseStatus::ClientClosed.as_str().to_string(),
        passthrough: false,
        ended_at: t0 + 0.2,
    });
    wq.flush().await;

    let guard = shared.lock();
    let rec = guard
        .records
        .get("handoff-drop")
        .expect("handoff-drop present");
    assert_eq!(rec.state, "error");
    assert_eq!(rec.event_count, 1);
    assert_eq!(
        rec.sse_diagnostics.as_ref().map(|d| d.event_count),
        Some(1),
        "diagnostics must survive a dropped TakeSseParserState receiver"
    );
}

#[tokio::test]
async fn forget_record_cleans_up_raw_streams_and_never_resurrects_deleted_records() {
    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, _events_rx) = broadcast::channel::<ProxyEvent>(256);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    let t0 = 1_792_000_000.0;
    wq.save_record(make_streaming_record("rec-forget", t0));
    let id_forget: Arc<str> = Arc::from("rec-forget");
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&id_forget),
        t0,
        Bytes::from_static(b"data: before\n\n"),
        t0 + 0.1,
        false,
    );
    wq.flush().await;
    assert!(shared.lock().records.contains_key("rec-forget"));

    wq.forget_record("rec-forget".to_string());
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&id_forget),
        t0,
        Bytes::from_static(b"data: after\n\n"),
        t0 + 0.2,
        false,
    );
    wq.finalize_sse_raw(FinalizeSseRawParams {
        record_id: "rec-forget".to_string(),
        headers_at_s: t0,
        state: "complete".to_string(),
        status_code: Some(200),
        error: None,
        interruption_reason: None,
        response: None,
        timings: None,
        end_reason: SseStatus::ServerClosed.as_str().to_string(),
        passthrough: false,
        ended_at: t0 + 0.3,
    });
    wq.flush().await;
    assert!(
        !shared.lock().records.contains_key("rec-forget"),
        "ForgetRecord must prevent deleted record resurrection"
    );

    // Also verify external clear (discard_captures) followed by raw chunks never resurrects.
    wq.save_record(make_streaming_record("rec-cleared", t0));
    let id_cleared: Arc<str> = Arc::from("rec-cleared");
    wq.enqueue_sse_raw_chunk(
        Arc::clone(&id_cleared),
        t0,
        Bytes::from_static(b"data: one\n\n"),
        t0 + 0.1,
        false,
    );
    wq.flush().await;
    shared.lock().discard_captures().expect("discard_captures");

    wq.enqueue_sse_raw_chunk(
        Arc::clone(&id_cleared),
        t0,
        Bytes::from_static(b"data: two\n\n"),
        t0 + 0.2,
        false,
    );
    wq.finalize_sse_raw(FinalizeSseRawParams {
        record_id: "rec-cleared".to_string(),
        headers_at_s: t0,
        state: "complete".to_string(),
        status_code: Some(200),
        error: None,
        interruption_reason: None,
        response: None,
        timings: None,
        end_reason: SseStatus::ServerClosed.as_str().to_string(),
        passthrough: false,
        ended_at: t0 + 0.3,
    });
    wq.flush().await;
    assert!(
        !shared.lock().records.contains_key("rec-cleared"),
        "external clear must prevent deleted record resurrection"
    );
}

#[tokio::test]
async fn coalesced_sse_event_notifications_fire_once_per_record_after_state_commit() {
    const RECORDS: usize = 3;
    const EVENTS_PER_RECORD: usize = 10;

    let engine = EngineState::open_in_memory(47821).expect("open in-memory EngineState");
    let shared: SharedProxyState = Arc::new(Mutex::new(engine));
    let (events_tx, mut events_rx) = broadcast::channel::<ProxyEvent>(1024);
    let wq = RecordWriteQueue::spawn(Arc::clone(&shared), events_tx);

    let t0 = 1_792_000_000.0;
    for r in 0..RECORDS {
        wq.save_record(make_streaming_record(&format!("sse-notif-{r}"), t0));
    }
    wq.flush().await;
    while events_rx.try_recv().is_ok() {}

    for seq in 1..=EVENTS_PER_RECORD {
        for r in 0..RECORDS {
            let id: Arc<str> = Arc::from(format!("sse-notif-{r}"));
            wq.enqueue_sse_raw_chunk(
                id,
                t0,
                Bytes::from(format!("data: ev-{seq}\n\n")),
                t0 + seq as f64 * 0.01,
                false,
            );
        }
    }

    // Await timed batch commit without calling flush() and assert EngineState already holds
    // every event the moment ProxyEvent::SseEvent is observed.
    let mut sse_notifs: HashMap<String, Vec<u64>> = HashMap::new();
    let seen_all = tokio::time::timeout(std::time::Duration::from_millis(500), async {
        loop {
            match events_rx.recv().await {
                Ok(ProxyEvent::SseEvent {
                    record_id,
                    sequence,
                }) => {
                    let guard = shared.lock();
                    let rec = guard.records.get(&record_id).expect("record committed");
                    assert_eq!(
                        rec.event_count, sequence,
                        "EngineState must commit event_count before ProxyEvent::SseEvent fires"
                    );
                    assert_eq!(
                        rec.events.len(),
                        sequence as usize,
                        "EngineState must commit events before ProxyEvent::SseEvent fires"
                    );
                    drop(guard);
                    sse_notifs.entry(record_id).or_default().push(sequence);
                    if sse_notifs.len() == RECORDS
                        && sse_notifs
                            .values()
                            .all(|seqs| seqs.last() == Some(&(EVENTS_PER_RECORD as u64)))
                    {
                        break;
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("events_rx closed"),
            }
        }
    })
    .await;
    assert!(seen_all.is_ok(), "timed out waiting for SseEvent notices");

    for r in 0..RECORDS {
        let key = format!("sse-notif-{r}");
        let seqs = sse_notifs.get(&key).expect("missing record notification");
        assert_eq!(
            seqs.len(),
            1,
            "expected coalesced single SseEvent per batch for {key}, got {seqs:?}"
        );
        assert_eq!(seqs[0], EVENTS_PER_RECORD as u64);
    }
}

#[test]
fn sse_parser_cursor_draining_and_inline_identity_decoder() {
    // Inline Identity decoder returns Identity with zero worker threads for identity/empty/None.
    assert!(
        IncrementalSseDecoder::from_content_encoding(None)
            .unwrap()
            .is_identity()
    );
    assert!(
        IncrementalSseDecoder::from_content_encoding(Some(""))
            .unwrap()
            .is_identity()
    );
    assert!(
        IncrementalSseDecoder::from_content_encoding(Some(" IDENTITY "))
            .unwrap()
            .is_identity()
    );
    assert!(
        !IncrementalSseDecoder::from_content_encoding(Some("gzip"))
            .unwrap()
            .is_identity()
    );

    // Cursor-based SseParser::feed across partial chunks, CRLF/LF, BOM, multi-line data, oversized.
    let mut parser = SseParser::new();
    let chunks: &[&[u8]] = &[
        b"\xef\xbb\xbfdata: a\r",
        b"\ndata: b\r\n\r",
        b"\nevent: custom\ndata: c\n\n: comment\n\ndata: d",
        b"one\n\n",
    ];
    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(parser.feed(chunk, false).unwrap());
    }
    assert_eq!(parser.buffered_len(), 0);
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].data.as_deref(), Some("a\nb"));
    assert!(events[0].dispatch);
    assert_eq!(events[1].event.as_deref(), Some("custom"));
    assert_eq!(events[1].data.as_deref(), Some("c"));
    assert!(!events[2].dispatch);
    assert_eq!(events[3].data.as_deref(), Some("done"));

    // Oversized event preserves preceding completed event and exact raw tail.
    let mut wire = b"data: keep\n\ndata: ".to_vec();
    wire.extend(vec![b'z'; MAX_EVENT + 1]);
    wire.extend_from_slice(b"\r\n\r\n");
    let err = SseParser::new().feed(&wire, false).unwrap_err();
    assert_eq!(err.events.len(), 1);
    assert_eq!(err.events[0].data.as_deref(), Some("keep"));
    let mut rebuilt = err.events[0].raw_bytes.clone();
    rebuilt.extend_from_slice(&err.raw);
    assert_eq!(rebuilt, wire);
}
