//! Write-behind persistence (`Storage` background writer), record preparation outside the
//! engine lock, and retention eviction order.

use std::path::PathBuf;

use streamglass_core::{
    CaptureRecord, CoreError, EngineState, HttpMessage, MAX_INSPECTED_RECORDS, MAX_LIMITED_BYTES,
    RecordWrite, RetentionLimits, SseEvent, Storage,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "streamglass-write-behind-{label}-{}",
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

fn event(sequence: u64) -> SseEvent {
    SseEvent {
        event: Some("message".to_string()),
        data: Some(format!("{{\"n\":{sequence}}}")),
        raw: Some(format!("data: {{\"n\":{sequence}}}\n\n")),
        dispatch: Some(true),
        sequence,
        ..Default::default()
    }
}

fn record(id: &str, started_at: f64, events: usize) -> CaptureRecord {
    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        url: format!("https://api.example.test/{id}"),
        method: "GET".to_string(),
        device: "127.0.0.1".to_string(),
        started_at,
        state: "streaming".to_string(),
        event_count: events as u64,
        events: (1..=events as u64).map(event).collect(),
        request: Some(HttpMessage {
            url: Some(format!("https://api.example.test/{id}")),
            method: Some("GET".to_string()),
            ..Default::default()
        }),
        is_sse: if events > 0 { Some(true) } else { None },
        ..Default::default()
    }
}

fn limits(limited_records: usize) -> RetentionLimits {
    RetentionLimits {
        limited_records,
        limited_bytes: MAX_LIMITED_BYTES,
        inspected_records: MAX_INSPECTED_RECORDS,
    }
}

fn stored_ids(storage: &Storage) -> Vec<String> {
    let conn = storage.connection();
    let mut stmt = conn
        .prepare("SELECT id FROM records ORDER BY id")
        .expect("prepare");
    stmt.query_map([], |row| row.get::<_, String>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect()
}

fn stored_seqs(storage: &Storage, id: &str) -> Vec<i64> {
    let conn = storage.connection();
    let mut stmt = conn
        .prepare("SELECT seq FROM events WHERE record=?1 ORDER BY seq")
        .expect("prepare");
    stmt.query_map([id], |row| row.get::<_, i64>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect()
}

fn stored_event_data(storage: &Storage, id: &str) -> Vec<String> {
    let conn = storage.connection();
    let mut stmt = conn
        .prepare("SELECT payload FROM events WHERE record=?1 ORDER BY seq")
        .expect("prepare");
    stmt.query_map([id], |row| row.get::<_, String>(0))
        .expect("query")
        .map(|row| row.expect("row"))
        .collect()
}

fn write(id: &str, payload: &str, rewrite: bool, start: usize, events: &[&str]) -> RecordWrite {
    RecordWrite {
        id: id.to_string(),
        started_at: 1.0,
        payload: payload.to_string(),
        lazy_payload: None,
        payload_seq: None,
        rewrite,
        event_start: start,
        events: events.iter().map(|e| (*e).to_string()).collect(),
        new_record: false,
    }
}

#[test]
fn write_behind_round_trip_survives_reopen() {
    let dir = TempDir::new("round-trip");
    {
        let mut state = EngineState::open(&dir.path, 47821, None).expect("open");
        state.set_retention_limits(limits(40));
        for n in 0..60u32 {
            let mut rec = record(&format!("r{n:03}"), f64::from(n), 3);
            rec.state = "complete".to_string();
            state.save_record(rec).expect("save");
        }
        // Grow one record's events across many saves (pending -> complete style updates).
        let mut live = state.records["r059"].clone();
        for n in 4..=10u64 {
            live.events.push(event(n));
            live.event_count = n;
            state.save_record(live.clone()).expect("append");
        }
        // Pin one retained record and delete another explicitly.
        state.set_pin("r030", true).expect("pin");
        assert_eq!(state.delete_records(Some("r031"), None).expect("delete"), 1);
        // Dropping the state flushes and joins the writer.
    }

    let state = EngineState::open(&dir.path, 47821, None).expect("reopen");
    let mut expected: Vec<String> = (20..60u32)
        .filter(|n| *n != 31)
        .map(|n| format!("r{n:03}"))
        .collect();
    expected.sort();
    let mut loaded: Vec<String> = state.records.keys().cloned().collect();
    loaded.sort();
    assert_eq!(loaded, expected, "evicted and deleted records stay gone");
    assert_eq!(state.records["r059"].events.len(), 10);
    assert_eq!(state.records["r059"].events[9].sequence, 10);
    assert_eq!(state.records["r030"].pinned, Some(true));
    assert_eq!(state.records["r020"].events.len(), 3);
    assert_eq!(stored_ids(&state.storage), expected);
    assert_eq!(state.storage.write_error_count(), 0);
    assert!(state.storage.last_write_error().is_none());
}

#[test]
fn explicit_flush_makes_queued_writes_visible_to_queries() {
    let storage = Storage::open_in_memory().expect("open");
    storage.enqueue_record_write(write("a", "{\"id\":\"a\"}", false, 0, &["e0", "e1"]), &[]);
    storage.flush();
    assert_eq!(stored_ids(&storage), vec!["a".to_string()]);
    assert_eq!(stored_seqs(&storage, "a"), vec![0, 1]);
}

#[test]
fn many_updates_and_event_appends_coalesce_into_final_rows() {
    let storage = Storage::open_in_memory().expect("open");
    let mut all: Vec<String> = Vec::new();
    for n in 0..200usize {
        let event = format!("e{n}");
        storage.enqueue_record_write(
            write("a", &format!("p{n}"), false, n, &[event.as_str()]),
            &[],
        );
        all.push(event);
    }
    storage.flush();
    assert_eq!(stored_event_data(&storage, "a"), all);
    assert_eq!(stored_seqs(&storage, "a"), (0..200).collect::<Vec<i64>>());
    let payload: String = storage
        .connection()
        .query_row("SELECT payload FROM records WHERE id='a'", [], |row| {
            row.get(0)
        })
        .expect("payload");
    assert_eq!(payload, "p199", "the latest payload wins");
}

#[test]
fn rewrite_resets_events_already_queued_or_stored() {
    let storage = Storage::open_in_memory().expect("open");
    storage.enqueue_record_write(write("a", "p0", false, 0, &["e0", "e1", "e2"]), &[]);
    storage.flush();

    // Stored rows 0..3, then an unflushed append, then a shrinking rewrite, then more appends.
    storage.enqueue_record_write(write("a", "p1", false, 3, &["e3"]), &[]);
    storage.enqueue_record_write(write("a", "p2", true, 0, &["n0", "n1"]), &[]);
    storage.enqueue_record_write(write("a", "p3", false, 2, &["n2"]), &[]);
    storage.flush();
    assert_eq!(stored_event_data(&storage, "a"), vec!["n0", "n1", "n2"]);
    assert_eq!(stored_seqs(&storage, "a"), vec![0, 1, 2]);
}

#[test]
fn delete_after_pending_upsert_leaves_nothing_and_later_save_survives() {
    let storage = Storage::open_in_memory().expect("open");
    storage.enqueue_record_write(write("keep", "k", false, 0, &["k0"]), &[]);
    storage.flush();

    storage.enqueue_record_write(write("gone", "g0", false, 0, &["g0"]), &[]);
    storage.enqueue_record_write(write("keep", "k2", false, 1, &["k1"]), &[]);
    storage.enqueue_delete_records(&["gone".to_string(), "keep".to_string()]);
    storage.enqueue_record_write(write("keep", "k3", false, 0, &["fresh"]), &[]);
    storage.flush();

    assert_eq!(stored_ids(&storage), vec!["keep".to_string()]);
    assert_eq!(stored_event_data(&storage, "keep"), vec!["fresh"]);
    assert!(stored_seqs(&storage, "gone").is_empty());
}

#[test]
fn evicting_ids_in_the_same_write_removes_stored_rows() {
    let storage = Storage::open_in_memory().expect("open");
    storage.enqueue_record_write(write("old", "o", false, 0, &["o0"]), &[]);
    storage.flush();
    storage.enqueue_record_write(write("new", "n", false, 0, &["n0"]), &["old".to_string()]);
    storage.flush();
    assert_eq!(stored_ids(&storage), vec!["new".to_string()]);
    assert!(stored_seqs(&storage, "old").is_empty());
}

#[test]
fn synchronous_storage_methods_see_queued_writes() {
    let mut storage = Storage::open_in_memory().expect("open");
    storage.enqueue_record_write(write("a", "{\"id\":\"a\"}", false, 0, &[]), &[]);
    // Clearing must apply after the queued upsert, not before it.
    storage.discard_captures().expect("discard");
    assert!(stored_ids(&storage).is_empty());

    let mut r = record("p", 1.0, 0);
    r.state = "complete".to_string();
    storage
        .save_record_and_evict(&r, 0, 0, &[])
        .expect("save record");
    storage.delete_records(&["p".to_string()]).expect("delete");
    assert!(stored_ids(&storage).is_empty());
}

#[test]
fn storage_save_rejects_oversized_capture_synchronously() {
    let mut storage = Storage::open_in_memory().expect("open");
    let mut huge = record("big", 1.0, 0);
    huge.error = Some("x".repeat(33 * 1024 * 1024));
    let err = storage
        .save_record_and_evict(&huge, 0, 0, &[])
        .expect_err("over the 32 MiB limit");
    assert!(matches!(err, CoreError::Validation(_)));
    assert!(stored_ids(&storage).is_empty());
}

#[test]
fn save_record_validation_errors_are_returned_synchronously() {
    let mut state = EngineState::open_in_memory(47821).expect("open");

    let mut huge = record("huge", 1.0, 0);
    huge.state = "complete".to_string();
    huge.error = Some("x".repeat(33 * 1024 * 1024));
    let (err, back) = state
        .try_save_record(huge)
        .expect_err("capture over 32 MiB is rejected");
    assert!(matches!(err, CoreError::Validation(ref m) if m.contains("32 MiB")));
    assert_eq!(back.id, "huge", "the record is handed back");
    assert!(!state.records.contains_key("huge"));

    // Pinned budget: a pinned record larger than the pinned byte budget is rejected too.
    let mut pinned = record("pinned", 2.0, 0);
    pinned.state = "complete".to_string();
    pinned.pinned = Some(true);
    pinned.error = Some("x".repeat(30 * 1024 * 1024));
    let mut accepted = 0;
    let mut rejected = None;
    for n in 0..16 {
        let mut next = pinned.clone();
        next.id = format!("pinned{n}");
        match state.save_record(next) {
            Ok(()) => accepted += 1,
            Err(err) => {
                rejected = Some(err);
                break;
            }
        }
    }
    assert!(accepted >= 1);
    let err = rejected.expect("pinned byte budget eventually rejects");
    assert!(
        matches!(err, CoreError::Validation(ref m) if m.contains("Pinned capture storage limit"))
    );
    assert_eq!(state.records.len(), accepted);
    assert_eq!(state.storage.write_error_count(), 0);
}

#[test]
fn eviction_order_uses_started_at_then_id_and_keeps_pinned() {
    let mut state = EngineState::open_in_memory(47821).expect("open");
    state.set_retention_limits(limits(5));

    let make = |id: &str, started: f64, pinned: bool| {
        let mut rec = record(id, started, 0);
        rec.state = "complete".to_string();
        if pinned {
            rec.pinned = Some(true);
        }
        rec
    };

    // Ties on started_at are ordered by id; "p0" is the oldest but pinned.
    for (id, started, pinned) in [
        ("p0", 1.0, true),
        ("d", 5.0, false),
        ("b", 5.0, false),
        ("c", 5.0, false),
        ("a", 5.0, false),
    ] {
        state.save_record(make(id, started, pinned)).expect("save");
    }
    assert_eq!(state.records.len(), 5);

    // Over the limit: the oldest unpinned (started_at tie -> smallest id) goes first.
    state.save_record(make("e", 6.0, false)).expect("save e");
    let mut ids: Vec<&str> = state.records.keys().map(String::as_str).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        ["b", "c", "d", "e", "p0"],
        "a evicted, pinned p0 stays"
    );

    state.save_record(make("f", 4.0, false)).expect("save f");
    let mut ids: Vec<&str> = state.records.keys().map(String::as_str).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        ["b", "c", "d", "e", "p0"],
        "f is the oldest and evicts itself"
    );
    assert!(!state.records.contains_key("f"));

    // Re-saving an existing record with a different order moves it in the eviction order.
    let mut moved = make("b", 10.0, false);
    moved.state = "complete".to_string();
    state.save_record(moved).expect("move b");
    state.save_record(make("g", 7.0, false)).expect("save g");
    let mut ids: Vec<&str> = state.records.keys().map(String::as_str).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["b", "d", "e", "g", "p0"], "c was the oldest unpinned");

    // Unpinning p0 makes it evictable (oldest started_at) at the next overflow.
    state.set_pin("p0", false).expect("unpin");
    state.save_record(make("h", 8.0, false)).expect("save h");
    let mut ids: Vec<&str> = state.records.keys().map(String::as_str).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["b", "d", "e", "g", "h"], "unpinned p0 is the oldest");

    state.storage.flush();
    let mut stored = stored_ids(&state.storage);
    stored.sort();
    let mut memory: Vec<String> = state.records.keys().cloned().collect();
    memory.sort();
    assert_eq!(stored, memory, "SQLite mirrors memory after eviction");
    // record_order has no evicted ids and no duplicates.
    let mut order = state.record_order.to_vec();
    order.sort();
    assert_eq!(order, memory);
}

#[test]
fn prepared_record_matches_direct_save_and_handles_event_index_race() {
    let mut direct = EngineState::open_in_memory(47821).expect("open");
    let mut prepared = EngineState::open_in_memory(47821).expect("open");

    let mut base = record("s", 1.0, 3);
    direct.save_record(base.clone()).expect("direct");
    let p = EngineState::prepare_record(base.clone()).expect("prepare");
    assert_eq!(p.record().id, "s");
    prepared
        .save_prepared(p)
        .map_err(|(e, _)| e)
        .expect("save prepared");

    // Append events; prepare against a stale hint (too high, too low) and fall back correctly.
    for (n, hint) in [(4u64, 3usize), (5, 0), (6, 99), (7, 6)] {
        base.events.push(event(n));
        base.event_count = n;
        direct.save_record(base.clone()).expect("direct append");
        let p = EngineState::prepare_record_from(base.clone(), hint).expect("prepare");
        prepared
            .save_prepared(p)
            .map_err(|(e, _)| e)
            .expect("prepared append");
    }
    assert_eq!(direct.record_sizes, prepared.record_sizes);
    assert_eq!(direct.event_rows, prepared.event_rows);

    // A shrink is a rewrite, whatever the hint says.
    base.events.truncate(2);
    base.event_count = 2;
    direct.save_record(base.clone()).expect("direct shrink");
    let p = EngineState::prepare_record_from(base.clone(), 6).expect("prepare");
    prepared
        .save_prepared(p)
        .map_err(|(e, _)| e)
        .expect("prepared shrink");
    assert_eq!(direct.event_rows, prepared.event_rows);

    direct.storage.flush();
    prepared.storage.flush();
    assert_eq!(
        stored_event_data(&direct.storage, "s"),
        stored_event_data(&prepared.storage, "s")
    );
    assert_eq!(stored_seqs(&prepared.storage, "s"), vec![0, 1]);
}

#[test]
fn concurrent_producers_and_flushes_keep_every_row() {
    let storage = std::sync::Arc::new(Storage::open_in_memory().expect("open"));
    let handles: Vec<_> = (0..4)
        .map(|worker| {
            let storage = std::sync::Arc::clone(&storage);
            std::thread::spawn(move || {
                let id = format!("w{worker}");
                for n in 0..300usize {
                    let event = format!("{id}-e{n}");
                    storage.enqueue_record_write(
                        write(&id, &format!("p{n}"), false, n, &[event.as_str()]),
                        &[],
                    );
                    if n % 97 == 0 {
                        storage.flush();
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("producer");
    }
    storage.flush();
    for worker in 0..4 {
        let id = format!("w{worker}");
        let expected: Vec<String> = (0..300).map(|n| format!("{id}-e{n}")).collect();
        assert_eq!(stored_event_data(&storage, &id), expected);
    }
    assert_eq!(storage.write_error_count(), 0);
}

#[test]
fn mixed_group_eviction_keeps_newest_per_group_and_insertion_order() {
    let mut state = EngineState::open_in_memory(47821).expect("open");
    state.set_retention_limits(RetentionLimits {
        limited_records: 7,
        limited_bytes: MAX_LIMITED_BYTES,
        inspected_records: 11,
    });
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    // (id, started_at, inspected) in insertion order, with many tied start times.
    let mut seen: Vec<(String, u64, bool)> = Vec::new();
    for n in 0..400u32 {
        let id = format!("m{n:04}");
        let started = next() % 40;
        let inspected = next() % 3 == 0;
        let mut rec = record(&id, started as f64, 0);
        rec.state = "complete".to_string();
        if inspected {
            rec.ssl_inspected = Some(true);
        }
        state.save_record(rec).expect("save");
        seen.push((id, started, inspected));
    }
    let keep = |inspected: bool, limit: usize| -> Vec<String> {
        let mut group: Vec<&(String, u64, bool)> =
            seen.iter().filter(|(_, _, i)| *i == inspected).collect();
        group.sort_by(|a, b| (b.1, &b.0).cmp(&(a.1, &a.0)));
        group
            .into_iter()
            .take(limit)
            .map(|(id, _, _)| id.clone())
            .collect()
    };
    let mut expected: Vec<String> = keep(false, 7);
    expected.extend(keep(true, 11));
    let expected_in_insertion_order: Vec<String> = seen
        .iter()
        .map(|(id, _, _)| id.clone())
        .filter(|id| expected.contains(id))
        .collect();
    assert_eq!(expected_in_insertion_order.len(), 18);
    assert_eq!(state.record_order.to_vec(), expected_in_insertion_order);
    assert_eq!(state.records.len(), 18);

    // Search sees the same insertion order.
    let found = state
        .search("url", "api.example.test", "contains")
        .expect("search");
    assert_eq!(found.ids, expected_in_insertion_order);

    state.storage.flush();
    let mut stored = stored_ids(&state.storage);
    stored.sort();
    let mut memory = expected_in_insertion_order.clone();
    memory.sort();
    assert_eq!(stored, memory, "SQLite mirrors memory after mixed eviction");
}

#[test]
fn evicted_new_records_never_reach_sqlite_but_stored_ones_are_deleted() {
    let dir = TempDir::new("never-stored");
    {
        let mut state = EngineState::open(&dir.path, 47821, None).expect("open");
        state.set_retention_limits(limits(3));
        for n in 0..6u32 {
            let mut rec = record(&format!("a{n}"), f64::from(n), 0);
            rec.state = "complete".to_string();
            state.save_record(rec).expect("save");
        }
        state.storage.flush();
        assert_eq!(stored_ids(&state.storage), vec!["a3", "a4", "a5"]);
    }
    // Reopened: records come from SQLite, so updating and evicting them must delete the rows.
    {
        let mut state = EngineState::open(&dir.path, 47821, None).expect("reopen");
        state.set_retention_limits(limits(3));
        let mut update = state.records["a3"].clone();
        update.url = "https://api.example.test/updated".to_string();
        state.save_record(update).expect("update loaded");
        for n in 6..9u32 {
            let mut rec = record(&format!("a{n}"), f64::from(n), 0);
            rec.state = "complete".to_string();
            state.save_record(rec).expect("save");
        }
        state.storage.flush();
        assert_eq!(stored_ids(&state.storage), vec!["a6", "a7", "a8"]);
        let mut memory: Vec<String> = state.records.keys().cloned().collect();
        memory.sort();
        assert_eq!(memory, vec!["a6", "a7", "a8"]);
    }
}

#[test]
fn record_saved_then_evicted_in_one_window_leaves_no_rows_and_can_return() {
    let mut state = EngineState::open_in_memory(47821).expect("open");
    state.set_retention_limits(limits(1));
    let save = |state: &mut EngineState, id: &str, at: f64, events: usize| {
        let mut rec = record(id, at, events);
        rec.state = "complete".to_string();
        state.save_record(rec).expect("save");
    };
    // Newest first so each older save is evicted by the very write that stores it.
    save(&mut state, "keep", 100.0, 2);
    save(&mut state, "old1", 1.0, 3);
    save(&mut state, "old2", 2.0, 3);
    // An evicted id saved again later is a fresh record and must persist when retained.
    save(&mut state, "old1", 200.0, 1);
    state.storage.flush();
    assert_eq!(stored_ids(&state.storage), vec!["old1"]);
    assert_eq!(stored_seqs(&state.storage, "old1"), vec![0]);
    assert!(stored_seqs(&state.storage, "old2").is_empty());
}

fn stored_payload(storage: &Storage, id: &str) -> (String, i64) {
    let conn = storage.connection();
    conn.query_row(
        "SELECT payload, length(CAST(payload AS BLOB)) FROM records WHERE id=?1",
        [id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
    )
    .expect("stored payload")
}

fn body_message(body: &[u8]) -> HttpMessage {
    streamglass_core::build_message_value(
        vec![(
            "content-type".to_string(),
            "application/octet-stream".to_string(),
        )],
        Some(body),
        false,
        Some(("https://api.example.test/body", "POST")),
        None,
    )
}

#[test]
fn numbering_a_record_stores_the_same_bytes_as_splicing_seq_into_its_payload() {
    // The way every save used to number a record: serialize without `seq`, then insert it.
    fn old_payload(rec: &CaptureRecord, seq: u64) -> String {
        let mut payload = rec.storage_payload_json().expect("payload");
        payload.insert_str(1, &format!("\"seq\":{seq},"));
        payload
    }

    let binary: Vec<u8> = (0..70_000)
        .map(|i| ((i * 131 + i / 251) % 256) as u8)
        .collect();
    let text = "{\"synthetic\":\"body\",\"quote\":\"\\\"\",\"tab\":\"\\t\"}".repeat(900);
    let bodies: Vec<(&str, Vec<u8>)> = vec![
        ("binary", binary),
        ("text", text.into_bytes()),
        ("empty", Vec::new()),
    ];

    let mut state = EngineState::open_in_memory(47821).expect("open");
    for (index, (label, body)) in bodies.iter().enumerate() {
        let id = format!("n-{label}");
        let mut rec = record(&id, 10.0 + index as f64, 0);
        rec.state = "pending".to_string();
        rec.request = Some(body_message(body));

        let prepared = EngineState::prepare_record(rec.clone()).expect("prepare");
        state
            .save_prepared(prepared)
            .map_err(|(e, _)| e)
            .expect("save");
        let seq = state.records[&id].seq.expect("numbered");
        let mut expected_rec = rec.clone();
        expected_rec.request_size = expected_rec.request.as_ref().and_then(|m| m.size);
        expected_rec.request_size_encoded =
            expected_rec.request.as_ref().and_then(|m| m.encoded_size);
        let expected = if body.is_empty() {
            old_payload(&expected_rec, seq)
        } else {
            // Counted (lazy) saves carry `seq` directly on the snapshot and serialize canonically
            // without allocating a second buffer to splice `"seq":N,` at the front.
            let mut numbered = expected_rec.clone();
            numbered.seq = Some(seq);
            let canonical = numbered.storage_payload_json().expect("canonical");
            assert_eq!(canonical.len(), old_payload(&expected_rec, seq).len());
            canonical
        };

        state.storage.flush();
        let (stored, stored_len) = stored_payload(&state.storage, &id);
        assert_eq!(stored, expected, "{label}: first save");
        assert_eq!(
            state.record_sizes[&id],
            expected.len(),
            "{label}: retention size is the stored payload size"
        );
        assert_eq!(stored_len as usize, expected.len());

        // The completion save already has its number, so its payload is a plain serialization.
        let mut done = state.records[&id].clone();
        done.state = "complete".to_string();
        done.status_code = Some(200);
        state.save_record(done.clone()).expect("complete");
        state.storage.flush();
        let (stored, _) = stored_payload(&state.storage, &id);
        assert_eq!(stored, state.records[&id].storage_payload_json().unwrap());
        assert_eq!(state.records[&id].seq, Some(seq));
        assert_eq!(state.record_sizes[&id], stored.len());
    }
}

#[test]
fn queued_write_with_a_seq_is_sized_and_stored_like_the_spliced_payload() {
    let storage = Storage::open_in_memory().expect("open");
    let mut first = write("a", "{\"id\":\"a\",\"x\":1}", false, 0, &[]);
    first.payload_seq = Some(42);
    assert_eq!(
        first.stored_payload().unwrap(),
        "{\"seq\":42,\"id\":\"a\",\"x\":1}"
    );
    storage.enqueue_record_write(first, &[]);
    storage.flush();
    assert_eq!(
        stored_payload(&storage, "a").0,
        "{\"seq\":42,\"id\":\"a\",\"x\":1}"
    );

    // A later queued write of the same record replaces payload and numbering together.
    let mut older = write("b", "{\"id\":\"b\"}", false, 0, &[]);
    older.payload_seq = Some(7);
    storage.enqueue_record_write(older, &[]);
    storage.enqueue_record_write(
        write(
            "b",
            "{\"id\":\"b\",\"seq\":7,\"state\":\"complete\"}",
            false,
            0,
            &[],
        ),
        &[],
    );
    storage.flush();
    assert_eq!(
        stored_payload(&storage, "b").0,
        "{\"id\":\"b\",\"seq\":7,\"state\":\"complete\"}"
    );
}

// ---------------------------------------------------------------------------
// Counted payload lengths and writer-thread serialization
// ---------------------------------------------------------------------------

/// Small deterministic generator so failures are reproducible.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn bytes_upto(&mut self, max: usize) -> Vec<u8> {
        let len = self.below(max);
        self.bytes(len)
    }

    fn text_upto(&mut self, max: usize) -> String {
        let pieces = self.below(max);
        self.text(pieces)
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }

    /// Text drawn from pieces that stress JSON escaping and UTF-8 widths.
    fn text(&mut self, pieces: usize) -> String {
        const PIECES: &[&str] = &[
            "plain ascii ",
            "\"quoted\"",
            "back\\slash",
            "\n",
            "\r\n",
            "\t",
            "\u{8}\u{c}",
            "\u{0}",
            "\u{1}\u{1f}",
            "\u{7f}",
            "é",
            "漢字",
            "😀🚀",
            "\u{fffd}",
            "\u{2028}\u{2029}",
            "/",
            "{\"k\":[1,2,3]}",
        ];
        let mut out = String::new();
        for _ in 0..pieces {
            out.push_str(PIECES[self.below(PIECES.len())]);
        }
        out
    }
}

fn random_message(rng: &mut Lcg, scale: usize) -> HttpMessage {
    let mut headers: Vec<(String, String)> = (0..rng.below(5))
        .map(|_| (format!("x-{}", rng.text(1)), rng.text(2)))
        .collect();
    let mut msg = match rng.below(5) {
        // Built from raw bytes the way the proxy builds it (binary, text, identity).
        0 => {
            let raw = rng.bytes_upto(scale + 1);
            streamglass_core::build_message_value(
                headers.clone(),
                Some(&raw),
                false,
                Some(("https://h.test/", "POST")),
                None,
            )
        }
        1 => {
            let raw = rng.text_upto(scale / 8 + 1).into_bytes();
            streamglass_core::build_message_value(
                headers.clone(),
                Some(&raw),
                false,
                None,
                Some(200),
            )
        }
        // Empty and unavailable bodies.
        2 => streamglass_core::build_message_value(
            headers.clone(),
            Some(&[]),
            false,
            None,
            Some(204),
        ),
        3 => streamglass_core::build_message_value(headers.clone(), None, true, None, Some(200)),
        // Free-form strings in every text field.
        _ => HttpMessage {
            headers: std::mem::take(&mut headers),
            body: rng.text_upto(scale / 8 + 1),
            body_base64: rng.text_upto(scale / 16 + 1),
            body_preview: (rng.below(2) == 0).then(|| rng.text_upto(scale / 16 + 1)),
            url: (rng.below(2) == 0).then(|| rng.text(3)),
            ..Default::default()
        },
    };
    if rng.below(4) == 0 {
        msg.body_preview = Some(rng.text_upto(scale / 16 + 1));
    }
    if rng.below(4) == 0 {
        msg.extra.insert(
            "custom".to_string(),
            serde_json::json!({"t": rng.text(4), "n": 1.5}),
        );
    }
    msg
}

fn random_record(rng: &mut Lcg, index: usize, scale: usize) -> CaptureRecord {
    let events = if rng.below(3) == 0 { rng.below(6) } else { 0 };
    let mut rec = record(&format!("prop-{index}"), 1.0 + index as f64 * 0.375, events);
    rec.state = ["pending", "complete", "streaming", "error"][rng.below(4)].to_string();
    rec.url = format!("https://h.test/{}", rng.text(2));
    rec.request = rng.below(6).ne(&0).then(|| random_message(rng, scale));
    rec.response = rng.below(6).ne(&0).then(|| random_message(rng, scale));
    rec.error = (rng.below(5) == 0).then(|| rng.text(3));
    rec.logs = (rng.below(5) == 0).then(|| vec![serde_json::json!({"m": rng.text(3)})]);
    rec.annotation = (rng.below(5) == 0).then(|| streamglass_core::CaptureAnnotation {
        note: rng.text(2),
        color: String::new(),
    });
    rec.pinned = (rng.below(8) == 0).then_some(true);
    // Fixed, so two saves of the same record do not differ by the clock's digits.
    rec.ended_at = Some(rec.started_at + 1.25);
    rec.duration_ms = Some(1250.0);
    for ev in &mut rec.events {
        ev.data = Some(rng.text(3));
        ev.raw = Some(rng.text(3));
    }
    rec
}

#[test]
fn counted_length_equals_serialized_length_for_random_records() {
    let mut rng = Lcg(0x9E37_79B9_7F4A_7C15);
    for index in 0..600 {
        let scale = [0, 40, 3_000, 30_000, 120_000][rng.below(5)];
        let rec = random_record(&mut rng, index, scale);
        let json = rec.storage_payload_json().expect("serialize");
        assert_eq!(
            rec.storage_payload_len().expect("count"),
            json.len(),
            "record {index} (scale {scale})"
        );
    }
}

#[test]
fn counted_length_is_exact_for_a_near_cap_record_and_for_empty_ones() {
    let mut rng = Lcg(42);
    let mut big = record("near-cap", 1.0, 0);
    // About 6 MiB of binary: its lossy text and base64 together stay under the 32 MiB cap.
    let raw = rng.bytes(6 * 1024 * 1024);
    big.request = Some(streamglass_core::build_message_value(
        Vec::new(),
        Some(&raw),
        false,
        Some(("https://h.test/", "POST")),
        None,
    ));
    assert_eq!(
        big.storage_payload_len().unwrap(),
        big.storage_payload_json().unwrap().len()
    );

    let empty = CaptureRecord::default();
    assert_eq!(
        empty.storage_payload_len().unwrap(),
        empty.storage_payload_json().unwrap().len()
    );
    let mut with_empty_bodies = record("empty", 1.0, 0);
    with_empty_bodies.request = Some(HttpMessage::default());
    with_empty_bodies.response = Some(HttpMessage::default());
    assert_eq!(
        with_empty_bodies.storage_payload_len().unwrap(),
        with_empty_bodies.storage_payload_json().unwrap().len()
    );
}

#[test]
fn counting_does_not_disturb_later_serialization() {
    // The counting mode lives in thread-locals; ordinary serialization afterwards is unchanged.
    let mut rng = Lcg(7);
    let rec = random_record(&mut rng, 1, 30_000);
    let before = rec.storage_payload_json().unwrap();
    let _ = rec.storage_payload_len().unwrap();
    assert_eq!(rec.storage_payload_json().unwrap(), before);
    let value = serde_json::to_string(&rec).unwrap();
    assert!(value.contains("\"id\":\"prop-1\""));
    if let Some(req) = &rec.request {
        assert!(value.contains(&serde_json::to_string(&req.body).unwrap()));
    }
}

#[test]
fn stored_rows_of_prepared_records_are_byte_identical_to_the_eager_payload() {
    let mut rng = Lcg(0xDEAD_BEEF_1234_5678);
    let mut state = EngineState::open_in_memory(47821).expect("open");
    let mut ids = Vec::new();
    for index in 0..150 {
        let scale = [0, 40, 3_000, 30_000, 120_000][rng.below(5)];
        let rec = random_record(&mut rng, index, scale);
        let prepared = EngineState::prepare_record(rec).expect("prepare");
        state
            .save_prepared(prepared)
            .map_err(|(e, _)| e)
            .expect("save");
        ids.push(format!("prop-{index}"));
        // Update some records again: the second save carries its number already.
        if rng.below(3) == 0 {
            let mut again = state.records[ids.last().unwrap()].clone();
            again.state = "complete".to_string();
            again.status_code = Some(200);
            let prepared = EngineState::prepare_record(again).expect("prepare");
            state
                .save_prepared(prepared)
                .map_err(|(e, _)| e)
                .expect("save again");
        }
    }
    state.storage.flush();
    for id in &ids {
        let Some(rec) = state.records.get(id) else {
            continue;
        };
        let (stored, stored_len) = stored_payload(&state.storage, id);
        // The first save numbered the record by splicing `seq` in front; a later save wrote the
        // plain serialization. Either way the row is the eager payload of what is in memory.
        let plain = rec.storage_payload_json().unwrap();
        let mut spliced = {
            let mut unnumbered = rec.clone();
            unnumbered.seq = None;
            unnumbered.storage_payload_json().unwrap()
        };
        spliced.insert_str(1, &format!("\"seq\":{},", rec.seq.unwrap()));
        assert!(
            stored == plain || stored == spliced,
            "{id}: stored bytes differ from the eager payload"
        );
        assert_eq!(stored_len as usize, stored.len());
        let event_bytes: usize = {
            let conn = state.storage.connection();
            conn.query_row(
                "SELECT COALESCE(SUM(length(CAST(payload AS BLOB))), 0) FROM events WHERE record=?1",
                [id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap() as usize
        };
        assert_eq!(
            state.record_sizes[id],
            stored.len() + event_bytes,
            "{id}: retention size is the stored payload plus its event rows"
        );
    }
}

#[test]
fn eviction_decisions_are_identical_for_counted_and_eager_saves() {
    let mut rng = Lcg(0xABCD_EF01_2345_6789);
    let bytes_limit = 600 * 1024;
    let retention = RetentionLimits {
        limited_records: 40,
        limited_bytes: bytes_limit,
        inspected_records: MAX_INSPECTED_RECORDS,
    };
    let mut counted = EngineState::open_in_memory(47821).expect("open");
    let mut eager = EngineState::open_in_memory(47821).expect("open");
    counted.set_retention_limits(retention);
    eager.set_retention_limits(retention);
    for index in 0..120 {
        let scale = [200, 20_000, 90_000][rng.below(3)];
        let mut rec = random_record(&mut rng, index, scale);
        rec.pinned = None;
        eager.save_record(rec.clone()).expect("eager");
        let prepared = EngineState::prepare_record(rec).expect("prepare");
        counted
            .save_prepared(prepared)
            .map_err(|(e, _)| e)
            .expect("counted");
        let mut a: Vec<_> = counted.records.keys().cloned().collect();
        let mut b: Vec<_> = eager.records.keys().cloned().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b, "retained ids after save {index}");
        assert_eq!(
            counted.record_sizes, eager.record_sizes,
            "sizes after save {index}"
        );
    }
    counted.storage.flush();
    eager.storage.flush();
    assert_eq!(stored_ids(&counted.storage), stored_ids(&eager.storage));
    assert!(
        counted.records.len() < 120,
        "the byte limit evicted something"
    );
}

#[test]
fn a_superseded_counted_write_is_never_serialized_and_the_last_one_is_stored() {
    let mut state = EngineState::open_in_memory(47821).expect("open");
    let mut rec = record("sup", 1.0, 0);
    rec.request = Some(body_message(&vec![0xAB; 40_000]));
    rec.state = "pending".to_string();
    let prepared = EngineState::prepare_record(rec).expect("prepare");
    state
        .save_prepared(prepared)
        .map_err(|(e, _)| e)
        .expect("save");
    let mut done = state.records["sup"].clone();
    done.state = "complete".to_string();
    let prepared = EngineState::prepare_record(done).expect("prepare");
    state
        .save_prepared(prepared)
        .map_err(|(e, _)| e)
        .expect("save done");
    state.storage.flush();
    let (stored, _) = stored_payload(&state.storage, "sup");
    assert_eq!(stored, state.records["sup"].storage_payload_json().unwrap());
    assert!(stored.contains("\"state\":\"complete\""));
}

#[test]
fn counted_saves_reload_to_the_same_records_after_reopen() {
    let dir = TempDir::new("counted-reopen");
    let mut rng = Lcg(0x1357_9BDF_2468_ACE0);
    let mut expected = Vec::new();
    {
        let mut state = EngineState::open(&dir.path, 47821, None).expect("open");
        for index in 0..40 {
            let mut rec = random_record(&mut rng, index, 60_000);
            rec.pinned = None;
            let prepared = EngineState::prepare_record(rec).expect("prepare");
            state
                .save_prepared(prepared)
                .map_err(|(e, _)| e)
                .expect("save");
        }
        for (id, rec) in &state.records {
            expected.push((
                id.clone(),
                rec.storage_payload_json().unwrap(),
                rec.events.len(),
            ));
        }
        // Dropping the state flushes and joins the writer.
    }
    expected.sort();
    let state = EngineState::open(&dir.path, 47821, None).expect("reopen");
    assert_eq!(state.records.len(), expected.len());
    for (id, payload, events) in expected {
        let rec = &state.records[&id];
        assert_eq!(rec.storage_payload_json().unwrap(), payload, "{id}");
        assert_eq!(rec.events.len(), events, "{id}");
    }
    assert_eq!(state.storage.write_error_count(), 0);
}
