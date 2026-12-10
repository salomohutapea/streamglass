//! Incremental compressed SSE streaming & forwarding, bounded paused-event queues,
//! Map Local SSE timed replay, and ordered async write-behind persistence.

use std::any::Any;
use std::collections::HashMap;
use std::fmt::{self, Formatter};
use std::fs::OpenOptions;
use std::future::{self, Future};
use std::io::{self, BufWriter, Write as _};
use std::mem;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, stream};
use http_body_util::combinators::BoxBody;
use http_body_util::{Empty, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use parking_lot::Mutex;
use streamglass_core::published::{SSE_FLAG_HAS_EVENT_RULES, SSE_FLAG_NETWORK_ENABLED};
use streamglass_core::{
    CaptureRecord, CoreError, EngineState, FlowRuleContext, HttpMessage, MAX_CAPTURE,
    ParsedSseEvent, PauseAccumulator, RuleRequest, RuleResponse, RunningGapStats, ScriptExecutor,
    SseDiagnostics, SseEvent, SseParser, SseStatus, TimingBreakdown, TimingInput,
    ensure_bodies_dir, resolve_spill_path, restrict_file_permissions, rules, scenarios,
    spill_events_filename, sse, storage, timings,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::SharedProxyState;
use crate::events::ProxyEvent;
use crate::gates::{GateManager, PausedSseQueue};

/// Type-erased HTTP response/request body used throughout `streamglass-proxy`.
pub type ProxyBoxBody = BoxBody<Bytes, io::Error>;

const THROTTLE_STEP_BYTES: usize = 16 * 1024;
const WRITE_BATCH_COALESCE_WINDOW: Duration = Duration::from_millis(20);
const WRITE_BATCH_MAX_COMMANDS: usize = 512;
const SSE_STORAGE_LIMIT_WARNING: &str =
    "SSE capture reached its storage limit; later events continue forwarding without retention.";
const SSE_OVERSIZED_WARNING: &str =
    "SSE event exceeds 8 MiB; remaining stream forwarded without event capture or editing.";

/// Whether throttling and capture rules are active or bypassed for a stream write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleBypass {
    /// Enforce configured download/upload throttling unless capture is paused mid-write.
    Active,
    /// Bypass throttling and forward immediately (for example when capture is paused).
    Bypassed,
}

impl From<bool> for ThrottleBypass {
    fn from(bypassed: bool) -> Self {
        if bypassed {
            Self::Bypassed
        } else {
            Self::Active
        }
    }
}

/// Build a full `ProxyBoxBody` with exact size hint.
#[must_use]
pub fn full_box_body(bytes: Bytes) -> ProxyBoxBody {
    use http_body_util::BodyExt as _;

    Full::new(bytes).map_err(|never| match never {}).boxed()
}

/// Bounded decoder worker for one SSE stream.
/// Uncompressed (`identity`) streams run inline with zero OS threads or channels.
pub enum IncrementalSseDecoder {
    Identity,
    Compressed {
        input: mpsc::Sender<sse::SseDecodeInput>,
        output: mpsc::Receiver<sse::SseDecodeOutput>,
    },
}

impl IncrementalSseDecoder {
    /// Start the decoder with bounded input and output queues for compressed encodings,
    /// or return `Self::Identity` with no worker thread for uncompressed streams.
    pub fn from_content_encoding(encoding: Option<&str>) -> Result<Self, CoreError> {
        let coding = encoding.unwrap_or("identity").trim().to_ascii_lowercase();
        match coding.as_str() {
            "" | "identity" => Ok(Self::Identity),
            _ => {
                let (input, output) = sse::bounded_sse_decoder(encoding)?;
                Ok(Self::Compressed { input, output })
            }
        }
    }

    /// Return `true` when the stream uses identity (uncompressed) encoding.
    #[must_use]
    pub fn is_identity(&self) -> bool {
        matches!(self, Self::Identity)
    }
}

/// Build an empty `ProxyBoxBody`.
#[must_use]
pub fn empty_box_body() -> ProxyBoxBody {
    use http_body_util::BodyExt as _;

    Empty::new().map_err(|never| match never {}).boxed()
}

/// Parser and diagnostic state maintained per fast-path SSE stream on [`RecordWriteQueue`].
#[derive(Debug, Clone)]
pub struct SseParserState {
    pub parser: Option<SseParser>,
    pub sequence: u64,
    pub retained_bytes: usize,
    pub capture_warning: Option<String>,
    pub gap_stats: RunningGapStats,
    pub diagnostics: SseDiagnostics,
}

impl SseParserState {
    /// Initialize fresh parser and diagnostic state for an SSE stream whose headers arrived at
    /// `headers_at_s`.
    #[must_use]
    pub fn new(headers_at_s: f64) -> Self {
        Self {
            parser: Some(SseParser::new()),
            sequence: 0,
            retained_bytes: 0,
            capture_warning: None,
            gap_stats: RunningGapStats::default(),
            diagnostics: SseDiagnostics {
                headers_at: Some(headers_at_s),
                ..Default::default()
            },
        }
    }
}

/// Parameters for finalizing a fast-path SSE capture record whose events were parsed on
/// [`RecordWriteQueue`].
pub struct FinalizeSseRawParams {
    pub record_id: String,
    pub headers_at_s: f64,
    pub state: String,
    pub status_code: Option<u16>,
    pub error: Option<String>,
    pub interruption_reason: Option<String>,
    pub response: Option<HttpMessage>,
    pub timings: Option<TimingBreakdown>,
    pub end_reason: String,
    pub passthrough: bool,
    pub ended_at: f64,
}

/// Parameters for finalizing an SSE capture record on [`RecordWriteQueue`].
pub struct FinalizeSseParams {
    pub record_id: String,
    pub state: String,
    pub status_code: Option<u16>,
    pub error: Option<String>,
    pub interruption_reason: Option<String>,
    pub response: Option<HttpMessage>,
    pub timings: Option<TimingBreakdown>,
    pub diagnostics: Option<SseDiagnostics>,
    pub ended_at: f64,
}

enum WriteCmd {
    SaveRecord(CaptureRecord),
    AppendSseEvent {
        record_id: String,
        event: Option<SseEvent>,
        spill: bool,
        event_count: u64,
        diagnostics: SseDiagnostics,
        capture_warning: Option<String>,
    },
    SseRawChunk {
        record_id: Arc<str>,
        headers_at_s: f64,
        data: Bytes,
        received_s: f64,
        timing_deferred: bool,
    },
    TakeSseParserState {
        record_id: String,
        headers_at_s: f64,
        reply: oneshot::Sender<SseParserState>,
    },
    FinalizeSseRaw(FinalizeSseRawParams),
    FinalizeSse(FinalizeSseParams),
    CancelPending {
        record_id: String,
        reason: String,
    },
    ForgetRecord(String),
    Flush(oneshot::Sender<()>),
}

fn is_urgent_cmd(cmd: &WriteCmd) -> bool {
    matches!(
        cmd,
        WriteCmd::Flush(_) | WriteCmd::TakeSseParserState { .. }
    )
}

/// Ordered async write-behind persistence queue so capture-only SQLite writes
/// never block SSE or large-body forwarding bytes.
#[derive(Clone)]
pub struct RecordWriteQueue {
    tx: mpsc::UnboundedSender<WriteCmd>,
}

impl fmt::Debug for RecordWriteQueue {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecordWriteQueue").finish()
    }
}

impl RecordWriteQueue {
    /// Spawn the background SQLite write-behind worker bound to `state` and `events_tx`.
    #[must_use]
    pub fn spawn(state: SharedProxyState, events_tx: broadcast::Sender<ProxyEvent>) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<WriteCmd>();
        let published = state.lock().published();
        tokio::spawn(async move {
            let mut raw_streams: HashMap<String, SseParserState> = HashMap::new();
            while let Some(cmd) = rx.recv().await {
                let mut hit_flush = is_urgent_cmd(&cmd);
                let mut batch = vec![cmd];
                if !hit_flush {
                    drain_ready_commands(&mut rx, &mut batch, &mut hit_flush);
                }
                if !hit_flush && batch.len() < WRITE_BATCH_MAX_COMMANDS {
                    let deadline = tokio::time::Instant::now() + WRITE_BATCH_COALESCE_WINDOW;
                    loop {
                        tokio::select! {
                            biased;
                            maybe_cmd = rx.recv() => {
                                match maybe_cmd {
                                    Some(next) => {
                                        hit_flush = is_urgent_cmd(&next);
                                        batch.push(next);
                                        if hit_flush || batch.len() >= WRITE_BATCH_MAX_COMMANDS {
                                            break;
                                        }
                                        drain_ready_commands(&mut rx, &mut batch, &mut hit_flush);
                                        if hit_flush || batch.len() >= WRITE_BATCH_MAX_COMMANDS {
                                            break;
                                        }
                                    }
                                    None => break,
                                }
                            }
                            _ = tokio::time::sleep_until(deadline) => break,
                        }
                    }
                }

                if batch.iter().all(|c| matches!(c, WriteCmd::Flush(_))) {
                    for c in batch {
                        if let WriteCmd::Flush(done) = c {
                            let _ = done.send(());
                        }
                    }
                    continue;
                }

                let state_clone = Arc::clone(&state);
                let events_clone = events_tx.clone();
                let published = Arc::clone(&published);
                let (returned_raw_streams, flush_senders) = task::spawn_blocking(move || {
                    // Wait out a backed-up disk here, not while holding the engine lock.
                    published.wait_for_write_capacity();
                    let flush_senders = apply_write_batch_owned(
                        &state_clone,
                        &events_clone,
                        &mut raw_streams,
                        batch,
                    );
                    (raw_streams, flush_senders)
                })
                .await
                .unwrap_or_default();
                raw_streams = returned_raw_streams;

                for done in flush_senders {
                    let _ = done.send(());
                }
            }
        });
        Self { tx }
    }

    /// Enqueue a full [`CaptureRecord`] save.
    pub fn save_record(&self, record: CaptureRecord) {
        let _ = self.tx.send(WriteCmd::SaveRecord(record));
    }

    /// Enqueue an incremental SSE event append (coalesced per record in the worker batch).
    pub fn append_sse_event(
        &self,
        record_id: String,
        event: Option<SseEvent>,
        event_count: u64,
        diagnostics: SseDiagnostics,
        capture_warning: Option<String>,
    ) {
        self.append_sse_event_inner(
            record_id,
            event,
            false,
            event_count,
            diagnostics,
            capture_warning,
        );
    }

    /// Enqueue an incremental SSE event that should be spilled to `<bodies_dir>/<id>.events.ndjson`
    /// rather than held in SQLite / RAM (used once retained bytes exceed `MAX_CAPTURE / 2`).
    pub fn append_sse_event_spilled(
        &self,
        record_id: String,
        event: SseEvent,
        event_count: u64,
        diagnostics: SseDiagnostics,
        capture_warning: Option<String>,
    ) {
        self.append_sse_event_inner(
            record_id,
            Some(event),
            true,
            event_count,
            diagnostics,
            capture_warning,
        );
    }

    fn append_sse_event_inner(
        &self,
        record_id: String,
        event: Option<SseEvent>,
        spill: bool,
        event_count: u64,
        diagnostics: SseDiagnostics,
        capture_warning: Option<String>,
    ) {
        let _ = self.tx.send(WriteCmd::AppendSseEvent {
            record_id,
            event,
            spill,
            event_count,
            diagnostics,
            capture_warning,
        });
    }

    /// Enqueue a raw wire chunk from a fast-path identity SSE stream to be parsed and coalesced
    /// on the write-behind worker thread.
    pub fn enqueue_sse_raw_chunk(
        &self,
        record_id: Arc<str>,
        headers_at_s: f64,
        data: Bytes,
        received_s: f64,
        timing_deferred: bool,
    ) {
        let _ = self.tx.send(WriteCmd::SseRawChunk {
            record_id,
            headers_at_s,
            data,
            received_s,
            timing_deferred,
        });
    }

    /// Flush all prior raw chunks for `record_id` and return its exact [`SseParserState`] so the
    /// stream can seamlessly transition from fast mode into the slow rule-processing loop.
    #[must_use]
    pub fn take_sse_parser_state(
        &self,
        record_id: String,
        headers_at_s: f64,
    ) -> oneshot::Receiver<SseParserState> {
        let (reply, rx) = oneshot::channel();
        let _ = self.tx.send(WriteCmd::TakeSseParserState {
            record_id,
            headers_at_s,
            reply,
        });
        rx
    }

    /// Enqueue finalization metadata for a fast-path SSE record parsed on this queue.
    pub fn finalize_sse_raw(&self, params: FinalizeSseRawParams) {
        let _ = self.tx.send(WriteCmd::FinalizeSseRaw(params));
    }

    /// Enqueue finalization metadata for a completed or errored SSE record.
    pub fn finalize_sse_record(&self, params: FinalizeSseParams) {
        let _ = self.tx.send(WriteCmd::FinalizeSse(params));
    }

    /// Enqueue finalization metadata for an SSE record (legacy positional API).
    // Kept at 9 arguments for cross-crate caller compatibility in
    // `crates/streamglass-app/tests/perf_parity.rs`.
    #[allow(clippy::too_many_arguments)]
    pub fn finalize_sse(
        &self,
        record_id: String,
        state: String,
        status_code: Option<u16>,
        error: Option<String>,
        interruption_reason: Option<String>,
        response: Option<HttpMessage>,
        timings: Option<TimingBreakdown>,
        diagnostics: Option<SseDiagnostics>,
        ended_at: f64,
    ) {
        self.finalize_sse_record(FinalizeSseParams {
            record_id,
            state,
            status_code,
            error,
            interruption_reason,
            response,
            timings,
            diagnostics,
            ended_at,
        });
    }

    /// Transition an still-`"pending"` capture record to `"error"` asynchronously.
    pub fn cancel_pending(&self, record_id: String, reason: String) {
        let _ = self.tx.send(WriteCmd::CancelPending { record_id, reason });
    }

    /// Enqueue deletion of a provisional record.
    pub fn forget_record(&self, record_id: String) {
        let _ = self.tx.send(WriteCmd::ForgetRecord(record_id));
    }

    /// Enqueue a flush barrier and return the receiver signaled once all prior writes commit.
    #[must_use]
    pub fn flush_receiver(&self) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.send(WriteCmd::Flush(tx));
        rx
    }

    /// Wait until all previously enqueued writes have been committed.
    pub async fn flush(&self) {
        let _ = self.flush_receiver().await;
    }
}

fn drain_ready_commands(
    rx: &mut mpsc::UnboundedReceiver<WriteCmd>,
    batch: &mut Vec<WriteCmd>,
    hit_flush: &mut bool,
) {
    while batch.len() < WRITE_BATCH_MAX_COMMANDS {
        match rx.try_recv() {
            Ok(next) => {
                *hit_flush = is_urgent_cmd(&next);
                batch.push(next);
                if *hit_flush || batch.len() >= WRITE_BATCH_MAX_COMMANDS {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

struct CoalescedAppend {
    record_id: String,
    events: Vec<SseEvent>,
    spilled_events: Vec<SseEvent>,
    event_count: u64,
    diagnostics: SseDiagnostics,
    capture_warning: Option<String>,
}

enum BatchedOp {
    SaveRecord(CaptureRecord),
    AppendSse(CoalescedAppend),
    ReplySseParserState {
        record_id: String,
        state: SseParserState,
        reply: oneshot::Sender<SseParserState>,
    },
    FinalizeSse(FinalizeSseParams),
    CancelPending {
        record_id: String,
        reason: String,
    },
    ForgetRecord(String),
}

#[derive(Default)]
struct BatchNotifications {
    record_states: Vec<(String, String)>,
    record_indices: HashMap<String, usize>,
    sse_events: Vec<(String, u64)>,
    sse_indices: HashMap<String, usize>,
    state_revision: Option<u64>,
}

impl BatchNotifications {
    fn record_updated(&mut self, id: String, state: String, revision: u64) {
        self.state_revision = Some(revision);
        if let Some(&idx) = self.record_indices.get(&id) {
            self.record_states[idx].1 = state;
        } else {
            let idx = self.record_states.len();
            self.record_indices.insert(id.clone(), idx);
            self.record_states.push((id, state));
        }
    }

    fn sse_appended(&mut self, record_id: String, sequence: u64) {
        if let Some(&idx) = self.sse_indices.get(&record_id) {
            self.sse_events[idx].1 = sequence;
        } else {
            let idx = self.sse_events.len();
            self.sse_indices.insert(record_id.clone(), idx);
            self.sse_events.push((record_id, sequence));
        }
    }

    fn record_forgotten(&mut self, id: &str, revision: u64) {
        self.state_revision = Some(revision);
        if let Some(idx) = self.record_indices.remove(id) {
            self.record_states[idx].0.clear();
        }
        if let Some(idx) = self.sse_indices.remove(id) {
            self.sse_events[idx].0.clear();
        }
    }

    fn emit(self, events_tx: &broadcast::Sender<ProxyEvent>) {
        for (id, state) in self.record_states {
            if !id.is_empty() {
                let _ = events_tx.send(ProxyEvent::RecordUpdated { id, state });
            }
        }
        for (record_id, sequence) in self.sse_events {
            if !record_id.is_empty() {
                let _ = events_tx.send(ProxyEvent::SseEvent {
                    record_id,
                    sequence,
                });
            }
        }
        if let Some(revision) = self.state_revision {
            let _ = events_tx.send(ProxyEvent::StateChanged { revision });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn feed_raw_chunk_into_stream(
    stream: &mut SseParserState,
    chunk: &[u8],
    end: bool,
    received_s: f64,
    timing_deferred: bool,
    record_id: &str,
    ops: &mut Vec<BatchedOp>,
    active_append: &mut HashMap<String, usize>,
) {
    let Some(parser) = stream.parser.as_mut() else {
        return;
    };
    let (parsed_events, hit_oversized) = match parser.feed(chunk, end) {
        Ok(evs) => (evs, false),
        Err(too_large) => {
            stream.parser = None;
            stream.capture_warning = Some(SSE_OVERSIZED_WARNING.to_string());
            (too_large.events, true)
        }
    };

    let mut new_events: Vec<SseEvent> = Vec::new();
    let mut spilled_events: Vec<SseEvent> = Vec::new();
    let mut dispatched_any = false;
    for item in parsed_events {
        if !item.dispatch {
            continue;
        }
        dispatched_any = true;
        stream.sequence += 1;
        let prev_at = stream
            .diagnostics
            .last_event_at
            .or(stream.diagnostics.headers_at);
        let gap_ms = prev_at.map(|p| ((received_s - p) * 1000.0).max(0.0));
        if let Some(g) = gap_ms {
            stream.diagnostics.gap_stats = Some(stream.gap_stats.add(g));
        }
        stream.diagnostics.first_event_at.get_or_insert(received_s);
        stream.diagnostics.last_event_at = Some(received_s);
        stream.diagnostics.event_count = stream.sequence;
        stream.diagnostics.event_bytes =
            Some(stream.diagnostics.event_bytes.unwrap_or(0) + item.raw_bytes.len() as u64);
        stream.retained_bytes += item.raw_bytes.len();
        if stream.capture_warning.is_none() {
            let ev = item.to_sse_event(
                stream.sequence,
                Some(received_s),
                gap_ms,
                Some(true),
                Some(received_s),
                Some(timing_deferred),
            );
            if stream.retained_bytes > MAX_CAPTURE / 2 {
                spilled_events.push(ev);
            } else {
                new_events.push(ev);
            }
        }
    }

    if !dispatched_any && !hit_oversized {
        return;
    }

    if let Some(&idx) = active_append.get(record_id)
        && let BatchedOp::AppendSse(coalesced) = &mut ops[idx]
    {
        if coalesced.capture_warning.is_none() {
            if !new_events.is_empty() {
                coalesced.events.extend(new_events);
            }
            if !spilled_events.is_empty() {
                coalesced.spilled_events.extend(spilled_events);
            }
        }
        coalesced.event_count = stream.sequence;
        coalesced.diagnostics = stream.diagnostics.clone();
        if let Some(warn) = &stream.capture_warning {
            coalesced.capture_warning = Some(warn.clone());
        }
        return;
    }

    let idx = ops.len();
    ops.push(BatchedOp::AppendSse(CoalescedAppend {
        record_id: record_id.to_string(),
        events: new_events,
        spilled_events,
        event_count: stream.sequence,
        diagnostics: stream.diagnostics.clone(),
        capture_warning: stream.capture_warning.clone(),
    }));
    active_append.insert(record_id.to_string(), idx);
}

/// Coalesce `AppendSseEvent` and `SseRawChunk` commands per record across the entire batch while
/// splitting groups at per-record barrier commands (`SaveRecord`, `TakeSseParserState`,
/// `FinalizeSse`, `FinalizeSseRaw`, `CancelPending`, `ForgetRecord`).
fn coalesce_batch(
    batch: Vec<WriteCmd>,
    raw_streams: &mut HashMap<String, SseParserState>,
) -> (Vec<BatchedOp>, Vec<oneshot::Sender<()>>) {
    let mut flush_senders = Vec::new();
    let mut ops = Vec::with_capacity(batch.len());
    let mut active_append: HashMap<String, usize> = HashMap::new();

    for cmd in batch {
        match cmd {
            WriteCmd::Flush(tx) => flush_senders.push(tx),
            WriteCmd::AppendSseEvent {
                record_id,
                event,
                spill,
                event_count,
                diagnostics,
                capture_warning,
            } => {
                if let Some(&idx) = active_append.get(&record_id)
                    && let BatchedOp::AppendSse(coalesced) = &mut ops[idx]
                {
                    if coalesced.capture_warning.is_none()
                        && capture_warning.is_none()
                        && let Some(ev) = event
                    {
                        if spill || !coalesced.spilled_events.is_empty() {
                            coalesced.spilled_events.push(ev);
                        } else {
                            coalesced.events.push(ev);
                        }
                    }
                    coalesced.event_count = event_count;
                    coalesced.diagnostics = diagnostics;
                    if capture_warning.is_some() {
                        coalesced.capture_warning = capture_warning;
                    }
                    continue;
                }

                let idx = ops.len();
                let mut events = Vec::new();
                let mut spilled_events = Vec::new();
                if capture_warning.is_none()
                    && let Some(ev) = event
                {
                    if spill {
                        spilled_events.push(ev);
                    } else {
                        events.push(ev);
                    }
                }
                ops.push(BatchedOp::AppendSse(CoalescedAppend {
                    record_id: record_id.clone(),
                    events,
                    spilled_events,
                    event_count,
                    diagnostics,
                    capture_warning,
                }));
                active_append.insert(record_id, idx);
            }
            WriteCmd::SseRawChunk {
                record_id,
                headers_at_s,
                data,
                received_s,
                timing_deferred,
            } => {
                let stream = if let Some(existing) = raw_streams.get_mut(record_id.as_ref()) {
                    existing
                } else {
                    raw_streams
                        .entry(record_id.to_string())
                        .or_insert_with(|| SseParserState::new(headers_at_s))
                };
                feed_raw_chunk_into_stream(
                    stream,
                    &data,
                    false,
                    received_s,
                    timing_deferred,
                    record_id.as_ref(),
                    &mut ops,
                    &mut active_append,
                );
            }
            WriteCmd::TakeSseParserState {
                record_id,
                headers_at_s,
                reply,
            } => {
                if reply.is_closed() {
                    continue;
                }
                let state = raw_streams
                    .remove(&record_id)
                    .unwrap_or_else(|| SseParserState::new(headers_at_s));
                active_append.remove(&record_id);
                ops.push(BatchedOp::ReplySseParserState {
                    record_id,
                    state,
                    reply,
                });
            }
            WriteCmd::FinalizeSseRaw(params) => {
                let mut stream = raw_streams
                    .remove(&params.record_id)
                    .unwrap_or_else(|| SseParserState::new(params.headers_at_s));
                if !params.passthrough && params.state == "complete" {
                    feed_raw_chunk_into_stream(
                        &mut stream,
                        &[],
                        true,
                        params.ended_at,
                        false,
                        &params.record_id,
                        &mut ops,
                        &mut active_append,
                    );
                }
                stream.diagnostics.end_reason = Some(params.end_reason);
                active_append.remove(&params.record_id);
                ops.push(BatchedOp::FinalizeSse(FinalizeSseParams {
                    record_id: params.record_id,
                    state: params.state,
                    status_code: params.status_code,
                    error: params.error,
                    interruption_reason: params.interruption_reason,
                    response: params.response,
                    timings: params.timings,
                    diagnostics: Some(stream.diagnostics),
                    ended_at: params.ended_at,
                }));
            }
            WriteCmd::SaveRecord(rec) => {
                active_append.remove(&rec.id);
                ops.push(BatchedOp::SaveRecord(rec));
            }
            WriteCmd::FinalizeSse(params) => {
                raw_streams.remove(&params.record_id);
                active_append.remove(&params.record_id);
                ops.push(BatchedOp::FinalizeSse(params));
            }
            WriteCmd::CancelPending { record_id, reason } => {
                raw_streams.remove(&record_id);
                active_append.remove(&record_id);
                ops.push(BatchedOp::CancelPending { record_id, reason });
            }
            WriteCmd::ForgetRecord(id) => {
                raw_streams.remove(&id);
                active_append.remove(&id);
                ops.push(BatchedOp::ForgetRecord(id));
            }
        }
    }

    (ops, flush_senders)
}

/// Move `stored.events` out of the map entry before cloning metadata so updates
/// never clone retained SSE events. Callers must restore via [`restore_record_events`]
/// if saving fails.
fn take_record_without_cloning_events(
    guard: &mut EngineState,
    record_id: &str,
    should_update: impl FnOnce(&CaptureRecord) -> bool,
) -> Option<(CaptureRecord, usize)> {
    let stored = guard.records.get_mut(record_id)?;
    if !should_update(stored) {
        return None;
    }
    let events = mem::take(&mut stored.events);
    let prev_len = events.len();
    let mut rec = stored.clone();
    rec.events = events;
    Some((rec, prev_len))
}

fn restore_record_events(
    guard: &mut EngineState,
    record_id: &str,
    mut events: Vec<SseEvent>,
    prev_len: usize,
) {
    if let Some(stored) = guard.records.get_mut(record_id) {
        events.truncate(prev_len);
        stored.events = events;
    }
}

fn append_spilled_events_to_disk(
    bodies_dir: &Path,
    record_id: &str,
    events: &[SseEvent],
) -> Result<String, CoreError> {
    ensure_bodies_dir(bodies_dir)?;
    let rel = spill_events_filename(record_id);
    let path = resolve_spill_path(bodies_dir, &rel)?;
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    restrict_file_permissions(&path);
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    for ev in events {
        let line = serde_json::to_string(ev)?;
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
    }
    writer.flush()?;
    Ok(rel)
}

/// Clean single-pass batch executor that coalesces per record across the batch
/// and emits at most one `RecordUpdated` and one `SseEvent` per record plus one `StateChanged`.
fn apply_write_batch_owned(
    state: &SharedProxyState,
    events_tx: &broadcast::Sender<ProxyEvent>,
    raw_streams: &mut HashMap<String, SseParserState>,
    batch: Vec<WriteCmd>,
) -> Vec<oneshot::Sender<()>> {
    let (ops, flush_senders) = coalesce_batch(batch, raw_streams);
    let mut notifications = BatchNotifications::default();
    let bodies_dir = state.lock().bodies_dir().to_path_buf();

    for op in ops {
        match op {
            BatchedOp::ForgetRecord(id) => {
                let mut guard = state.lock();
                let _ = guard.delete_records(Some(&id), None);
                let rev = guard.revision;
                drop(guard);
                notifications.record_forgotten(&id, rev);
            }
            BatchedOp::CancelPending { record_id, reason } => {
                let mut guard = state.lock();
                if let Some((mut rec, prev_len)) =
                    take_record_without_cloning_events(&mut guard, &record_id, |s| {
                        s.state == "pending"
                    })
                {
                    rec.state = "error".to_string();
                    if rec.error.is_none() {
                        rec.error = Some(reason);
                    }
                    match guard.try_save_record(rec) {
                        Ok(()) => {
                            let rev = guard.revision;
                            drop(guard);
                            notifications.record_updated(record_id, "error".to_string(), rev);
                        }
                        Err((_, rec)) => {
                            restore_record_events(&mut guard, &record_id, rec.events, prev_len);
                        }
                    }
                }
            }
            BatchedOp::SaveRecord(rec) => {
                let id = rec.id.clone();
                let rec_state = rec.state.clone();
                match EngineState::prepare_record(rec) {
                    Ok(prepared) => {
                        let mut guard = state.lock();
                        if let Err((err, _)) = guard.save_prepared(prepared) {
                            tracing::warn!(
                                record_id = %id,
                                error = %err,
                                "Write-behind save_record failed"
                            );
                        } else {
                            let rev = guard.revision;
                            drop(guard);
                            notifications.record_updated(id, rec_state, rev);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            record_id = %id,
                            error = %err,
                            "Write-behind prepare_record failed"
                        );
                    }
                }
            }
            BatchedOp::AppendSse(CoalescedAppend {
                record_id,
                events: merged_events,
                spilled_events: mut merged_spilled,
                event_count: final_count,
                diagnostics: final_diag,
                capture_warning: final_warn,
            }) => {
                // If this record already began spilling events to disk, spill all later events too
                // so sequence order stays strictly monotonic across `[rec.events, events_file]`.
                let already_spilling = {
                    let guard = state.lock();
                    guard
                        .records
                        .get(&record_id)
                        .and_then(|r| r.events_file.as_deref())
                        .is_some_and(|s| !s.is_empty())
                };
                let (inline_events, mut to_spill) = if already_spilling {
                    let mut all = merged_events;
                    all.append(&mut merged_spilled);
                    (Vec::new(), all)
                } else {
                    (merged_events, merged_spilled)
                };

                // Write any already-spilled events to disk outside the engine lock.
                let mut spill_result: Option<Result<(String, u64), String>> =
                    if !to_spill.is_empty() && final_warn.is_none() {
                        Some(
                            append_spilled_events_to_disk(&bodies_dir, &record_id, &to_spill)
                                .map(|rel| (rel, to_spill.len() as u64))
                                .map_err(|e| e.to_string()),
                        )
                    } else {
                        None
                    };

                let mut guard = state.lock();
                if let Some((mut rec, prev_len)) =
                    take_record_without_cloning_events(&mut guard, &record_id, |_| true)
                {
                    let prev_event_count = rec.event_count;
                    rec.event_count = final_count;
                    rec.sse_diagnostics = Some(final_diag);
                    if rec.capture_warning.is_none() && !inline_events.is_empty() {
                        rec.events.extend(inline_events);
                    }
                    if let Some(res) = spill_result.take() {
                        match res {
                            Ok((rel, added)) => {
                                rec.events_file = Some(rel);
                                rec.spilled_event_count =
                                    Some(rec.spilled_event_count.unwrap_or(0) + added);
                            }
                            Err(err) => {
                                rec.capture_warning = Some(format!(
                                    "{SSE_STORAGE_LIMIT_WARNING} (Disk spill failed: {err})"
                                ));
                            }
                        }
                    }
                    if let Some(warn) = final_warn {
                        rec.capture_warning = Some(warn);
                    }
                    let rec_state = rec.state.clone();
                    let saved = match guard.try_save_record(rec) {
                        Ok(()) => true,
                        Err((CoreError::Validation(_), mut rec)) if rec.events.len() > prev_len => {
                            // Overflowed SQLite's 32 MiB record limit: spill the newly added
                            // events to disk instead of dropping them.
                            let overflow: Vec<SseEvent> = rec.events.drain(prev_len..).collect();
                            let spill_res =
                                append_spilled_events_to_disk(&bodies_dir, &record_id, &overflow);
                            match spill_res {
                                Ok(rel) => {
                                    rec.events_file = Some(rel);
                                    rec.spilled_event_count = Some(
                                        rec.spilled_event_count.unwrap_or(0)
                                            + overflow.len() as u64,
                                    );
                                }
                                Err(_) => {
                                    rec.capture_warning =
                                        Some(SSE_STORAGE_LIMIT_WARNING.to_string());
                                }
                            }
                            match guard.try_save_record(*rec) {
                                Ok(()) => true,
                                Err((_, rec)) => {
                                    restore_record_events(
                                        &mut guard, &record_id, rec.events, prev_len,
                                    );
                                    false
                                }
                            }
                        }
                        Err((_, rec)) => {
                            restore_record_events(&mut guard, &record_id, rec.events, prev_len);
                            false
                        }
                    };
                    if saved {
                        let rev = guard.revision;
                        drop(guard);
                        if final_count > prev_event_count {
                            notifications.sse_appended(record_id.clone(), final_count);
                        }
                        notifications.record_updated(record_id, rec_state, rev);
                    }
                }
                to_spill.clear();
            }
            BatchedOp::ReplySseParserState {
                record_id,
                state: parser_state,
                reply,
            } => {
                if let Err(returned_state) = reply.send(parser_state) {
                    raw_streams.insert(record_id, returned_state);
                }
            }
            BatchedOp::FinalizeSse(FinalizeSseParams {
                record_id,
                state: new_state,
                status_code,
                error,
                interruption_reason,
                response,
                timings,
                diagnostics,
                ended_at,
            }) => {
                let mut guard = state.lock();
                if let Some((mut rec, prev_len)) =
                    take_record_without_cloning_events(&mut guard, &record_id, |s| {
                        s.state != "interrupted"
                    })
                {
                    rec.state = new_state.clone();
                    if let Some(code) = status_code {
                        rec.status_code = Some(code);
                    }
                    if error.is_some() && rec.error.is_none() {
                        rec.error = error;
                    }
                    if interruption_reason.is_some() {
                        rec.interruption_reason = interruption_reason;
                    }
                    if let Some(resp) = response {
                        rec.response = Some(resp);
                    }
                    if let Some(t) = timings {
                        rec.timings = Some(t);
                    }
                    if let Some(diag) = diagnostics {
                        rec.sse_diagnostics = Some(diag);
                    }
                    if rec.ended_at.is_none() {
                        rec.ended_at = Some(ended_at);
                        rec.duration_ms = Some(((ended_at - rec.started_at) * 1000.0).max(0.0));
                    }
                    match guard.try_save_record(rec) {
                        Ok(()) => {
                            let rev = guard.revision;
                            drop(guard);
                            notifications.record_updated(record_id, new_state, rev);
                        }
                        Err((_, rec)) => {
                            restore_record_events(&mut guard, &record_id, rec.events, prev_len);
                        }
                    }
                }
            }
        }
    }

    notifications.emit(events_tx);
    flush_senders
}

/// Sleep for `duration`, returning early with `false` if capture is paused or connection
/// is cancelled.
pub async fn cancellable_delay(
    duration: Duration,
    pause_rx: &mut watch::Receiver<(bool, u64)>,
    start_epoch: u64,
    conn_cancel: &CancellationToken,
) -> bool {
    if duration.is_zero() {
        return true;
    }
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        if conn_cancel.is_cancelled() {
            return false;
        }
        let (paused, epoch) = *pause_rx.borrow();
        if paused || epoch != start_epoch {
            return false;
        }
        tokio::select! {
            _ = &mut sleep => return true,
            _ = conn_cancel.cancelled() => return false,
            res = pause_rx.changed() => {
                if res.is_err() {
                    return false;
                }
                let (p, e) = *pause_rx.borrow();
                if p || e != start_epoch {
                    return false;
                }
            }
        }
    }
}

/// Forward `bytes` in 16 KiB steps, throttling at `download_kbps` unless bypassed or cancelled.
pub async fn send_throttled_bytes(
    out_tx: &mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
    bytes: Bytes,
    download_kbps: u64,
    bypass: ThrottleBypass,
    pause_rx: &mut watch::Receiver<(bool, u64)>,
    start_epoch: u64,
    conn_cancel: &CancellationToken,
) -> bool {
    if bytes.is_empty() {
        return true;
    }
    if bypass == ThrottleBypass::Bypassed || download_kbps == 0 {
        return out_tx.send(Ok(Frame::data(bytes))).await.is_ok();
    }
    for (idx, chunk) in bytes.chunks(THROTTLE_STEP_BYTES).enumerate() {
        let secs = (chunk.len() as f64 * 8.0) / (download_kbps as f64 * 1000.0);
        let delay = Duration::from_secs_f64(secs);
        if !cancellable_delay(delay, pause_rx, start_epoch, conn_cancel).await {
            if conn_cancel.is_cancelled() {
                return false;
            }
            let offset = idx * THROTTLE_STEP_BYTES;
            return out_tx
                .send(Ok(Frame::data(bytes.slice(offset..))))
                .await
                .is_ok();
        }
        if conn_cancel.is_cancelled() {
            return false;
        }
        if out_tx
            .send(Ok(Frame::data(bytes.slice(
                idx * THROTTLE_STEP_BYTES..(idx * THROTTLE_STEP_BYTES + chunk.len()),
            ))))
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

/// Convert a frame receiver channel into a streaming [`ProxyBoxBody`].
#[must_use]
pub fn receiver_to_box_body(rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>) -> ProxyBoxBody {
    let stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    BoxBody::new(StreamBody::new(stream))
}

/// Shared state, cancellation, and rule handles for an active SSE stream.
pub struct SseStreamContext {
    pub state: SharedProxyState,
    pub gates: Arc<GateManager>,
    pub write_queue: RecordWriteQueue,
    pub events_tx: broadcast::Sender<ProxyEvent>,
    pub ctx: FlowRuleContext,
    pub req: RuleRequest,
    pub resp: RuleResponse,
    pub headers_at_s: f64,
    pub start_epoch: u64,
    pub conn_cancel: CancellationToken,
    pub flow_hold: Option<Arc<dyn Any + Send + Sync>>,
}

struct FastSseState {
    upstream_body: Incoming,
    cancel_fut: Pin<Box<WaitForCancellationFutureOwned>>,
    stream_ctx: SseStreamContext,
    timing_input: TimingInput,
    record_id: Arc<str>,
    req_host: String,
}

enum SseMode {
    Fast(Box<FastSseState>),
    FastThrottle {
        fast: Box<FastSseState>,
        bytes: Bytes,
        offset: usize,
        download_kbps: u64,
        delay: Option<Pin<Box<dyn Future<Output = bool> + Send>>>,
    },
    TransitioningToSlow {
        fast: Box<FastSseState>,
        pending_chunk: Bytes,
        reply_rx: oneshot::Receiver<SseParserState>,
    },
    FlushingEof {
        flush_rx: oneshot::Receiver<()>,
        _flow_hold: Option<Arc<dyn Any + Send + Sync>>,
    },
    Slow {
        rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
    },
    Done,
}

struct SseForwardInner {
    mode: SseMode,
}

impl SseForwardInner {
    fn finalize_fast_cancelled(&mut self, fast: Box<FastSseState>) {
        let FastSseState {
            upstream_body,
            cancel_fut: _,
            mut stream_ctx,
            mut timing_input,
            record_id: _,
            req_host: _,
        } = *fast;
        drop(upstream_body);
        stream_ctx
            .gates
            .cancel_record(&stream_ctx.ctx.flow_id, "Client disconnected");
        let ended_at = storage::now_epoch_secs();
        let timings = build_sse_timings(&stream_ctx.ctx, &mut timing_input, None, ended_at);
        stream_ctx
            .write_queue
            .finalize_sse_raw(FinalizeSseRawParams {
                record_id: stream_ctx.ctx.flow_id,
                headers_at_s: stream_ctx.headers_at_s,
                state: "error".to_string(),
                status_code: Some(stream_ctx.resp.status_code),
                error: Some("Client disconnected".to_string()),
                interruption_reason: None,
                response: Some(stream_ctx.resp.to_http_message()),
                timings,
                end_reason: SseStatus::ClientClosed.as_str().to_string(),
                passthrough: stream_ctx.ctx.passthrough,
                ended_at,
            });
        let flush_rx = stream_ctx.write_queue.flush_receiver();
        self.mode = SseMode::FlushingEof {
            flush_rx,
            _flow_hold: stream_ctx.flow_hold.take(),
        };
    }

    fn finalize_fast_drop(fast: Box<FastSseState>) {
        let FastSseState {
            upstream_body,
            cancel_fut: _,
            stream_ctx,
            mut timing_input,
            record_id: _,
            req_host: _,
        } = *fast;
        drop(upstream_body);
        stream_ctx
            .gates
            .cancel_record(&stream_ctx.ctx.flow_id, "Client disconnected");
        let ended_at = storage::now_epoch_secs();
        let timings = build_sse_timings(&stream_ctx.ctx, &mut timing_input, None, ended_at);
        stream_ctx
            .write_queue
            .finalize_sse_raw(FinalizeSseRawParams {
                record_id: stream_ctx.ctx.flow_id,
                headers_at_s: stream_ctx.headers_at_s,
                state: "error".to_string(),
                status_code: Some(stream_ctx.resp.status_code),
                error: Some("Client disconnected".to_string()),
                interruption_reason: None,
                response: Some(stream_ctx.resp.to_http_message()),
                timings,
                end_reason: SseStatus::ClientClosed.as_str().to_string(),
                passthrough: stream_ctx.ctx.passthrough,
                ended_at,
            });
    }

    fn on_drop(&mut self) {
        match mem::replace(&mut self.mode, SseMode::Done) {
            SseMode::Fast(fast) | SseMode::FastThrottle { fast, .. } => {
                Self::finalize_fast_drop(fast);
            }
            SseMode::TransitioningToSlow { fast, reply_rx, .. } => {
                drop(reply_rx);
                Self::finalize_fast_drop(fast);
            }
            SseMode::FlushingEof { .. } | SseMode::Slow { .. } | SseMode::Done => {}
        }
    }

    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        use hyper::body::Body as _;

        loop {
            match &mut self.mode {
                SseMode::Fast(fast) => {
                    if fast.cancel_fut.as_mut().poll(cx).is_ready() {
                        let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                            SseMode::Fast(f) => f,
                            _ => unreachable!(),
                        };
                        self.finalize_fast_cancelled(fast);
                        continue;
                    }

                    match Pin::new(&mut fast.upstream_body).poll_frame(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(None) => {
                            let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                SseMode::Fast(f) => f,
                                _ => unreachable!(),
                            };
                            let FastSseState {
                                upstream_body,
                                cancel_fut: _,
                                mut stream_ctx,
                                mut timing_input,
                                record_id: _,
                                req_host: _,
                            } = *fast;
                            drop(upstream_body);
                            let ended_at = storage::now_epoch_secs();
                            let timings = build_sse_timings(
                                &stream_ctx.ctx,
                                &mut timing_input,
                                None,
                                ended_at,
                            );
                            stream_ctx
                                .write_queue
                                .finalize_sse_raw(FinalizeSseRawParams {
                                    record_id: stream_ctx.ctx.flow_id,
                                    headers_at_s: stream_ctx.headers_at_s,
                                    state: "complete".to_string(),
                                    status_code: Some(stream_ctx.resp.status_code),
                                    error: None,
                                    interruption_reason: None,
                                    response: Some(stream_ctx.resp.to_http_message()),
                                    timings,
                                    end_reason: SseStatus::ServerClosed.as_str().to_string(),
                                    passthrough: stream_ctx.ctx.passthrough,
                                    ended_at,
                                });
                            let flush_rx = stream_ctx.write_queue.flush_receiver();
                            self.mode = SseMode::FlushingEof {
                                flush_rx,
                                _flow_hold: stream_ctx.flow_hold.take(),
                            };
                            continue;
                        }
                        Poll::Ready(Some(Err(err))) => {
                            let err_msg = err.to_string();
                            let end_reason =
                                SseStatus::classify_end(Some(&err_msg)).as_str().to_string();
                            let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                SseMode::Fast(f) => f,
                                _ => unreachable!(),
                            };
                            let FastSseState {
                                upstream_body,
                                cancel_fut: _,
                                stream_ctx,
                                mut timing_input,
                                record_id: _,
                                req_host: _,
                            } = *fast;
                            drop(upstream_body);
                            let ended_at = storage::now_epoch_secs();
                            let timings = build_sse_timings(
                                &stream_ctx.ctx,
                                &mut timing_input,
                                None,
                                ended_at,
                            );
                            stream_ctx
                                .write_queue
                                .finalize_sse_raw(FinalizeSseRawParams {
                                    record_id: stream_ctx.ctx.flow_id,
                                    headers_at_s: stream_ctx.headers_at_s,
                                    state: "error".to_string(),
                                    status_code: Some(stream_ctx.resp.status_code),
                                    error: Some(err_msg.clone()),
                                    interruption_reason: None,
                                    response: Some(stream_ctx.resp.to_http_message()),
                                    timings,
                                    end_reason,
                                    passthrough: stream_ctx.ctx.passthrough,
                                    ended_at,
                                });
                            return Poll::Ready(Some(Err(io::Error::other(err_msg))));
                        }
                        Poll::Ready(Some(Ok(frame))) => {
                            let Ok(data) = frame.into_data() else {
                                continue;
                            };
                            if data.is_empty() {
                                continue;
                            }

                            let (paused_now, epoch_now) =
                                fast.stream_ctx.gates.current_pause_and_epoch();
                            if paused_now || epoch_now != fast.stream_ctx.start_epoch {
                                fast.stream_ctx.ctx.passthrough = true;
                            }
                            if fast.stream_ctx.ctx.bypass_rules(paused_now) {
                                return Poll::Ready(Some(Ok(Frame::data(data))));
                            }

                            let flags = fast.stream_ctx.gates.published().sse_fast_flags();
                            if flags == 0 {
                                let received_s = storage::now_epoch_secs();
                                fast.stream_ctx.write_queue.enqueue_sse_raw_chunk(
                                    Arc::clone(&fast.record_id),
                                    fast.stream_ctx.headers_at_s,
                                    data.clone(),
                                    received_s,
                                    false,
                                );
                                return Poll::Ready(Some(Ok(Frame::data(data))));
                            }

                            let snap = fast.stream_ctx.gates.published().snapshot();
                            if flags & SSE_FLAG_HAS_EVENT_RULES != 0
                                && rules::user_rules_match(
                                    &snap.rules,
                                    paused_now,
                                    &fast.stream_ctx.ctx,
                                    "event",
                                    &fast.stream_ctx.req.method,
                                    &fast.stream_ctx.req.url,
                                )
                            {
                                let reply_rx = fast.stream_ctx.write_queue.take_sse_parser_state(
                                    fast.stream_ctx.ctx.flow_id.clone(),
                                    fast.stream_ctx.headers_at_s,
                                );
                                let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                    SseMode::Fast(f) => f,
                                    _ => unreachable!(),
                                };
                                self.mode = SseMode::TransitioningToSlow {
                                    fast,
                                    pending_chunk: data,
                                    reply_rx,
                                };
                                continue;
                            }

                            let download_kbps = if flags & SSE_FLAG_NETWORK_ENABLED != 0 {
                                rules::network_for(
                                    &snap.traffic_tools.network,
                                    paused_now,
                                    &fast.stream_ctx.ctx,
                                    &fast.req_host,
                                )
                                .map(|n| n.download_kbps)
                                .unwrap_or(0)
                            } else {
                                0
                            };

                            let received_s = storage::now_epoch_secs();
                            if download_kbps == 0 {
                                fast.stream_ctx.write_queue.enqueue_sse_raw_chunk(
                                    Arc::clone(&fast.record_id),
                                    fast.stream_ctx.headers_at_s,
                                    data.clone(),
                                    received_s,
                                    false,
                                );
                                return Poll::Ready(Some(Ok(Frame::data(data))));
                            }

                            fast.stream_ctx.write_queue.enqueue_sse_raw_chunk(
                                Arc::clone(&fast.record_id),
                                fast.stream_ctx.headers_at_s,
                                data.clone(),
                                received_s,
                                true,
                            );
                            let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                SseMode::Fast(f) => f,
                                _ => unreachable!(),
                            };
                            self.mode = SseMode::FastThrottle {
                                fast,
                                bytes: data,
                                offset: 0,
                                download_kbps,
                                delay: None,
                            };
                            continue;
                        }
                    }
                }
                SseMode::FastThrottle {
                    fast,
                    bytes,
                    offset,
                    download_kbps,
                    delay,
                } => {
                    if *offset >= bytes.len() {
                        let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                            SseMode::FastThrottle { fast, .. } => fast,
                            _ => unreachable!(),
                        };
                        self.mode = SseMode::Fast(fast);
                        continue;
                    }
                    if delay.is_none() {
                        let end = (*offset + THROTTLE_STEP_BYTES).min(bytes.len());
                        let chunk_len = end - *offset;
                        let secs = (chunk_len as f64 * 8.0) / (*download_kbps as f64 * 1000.0);
                        let dur = Duration::from_secs_f64(secs);
                        let mut pause_rx = fast.stream_ctx.gates.subscribe_pause();
                        let start_epoch = fast.stream_ctx.start_epoch;
                        let conn_cancel = fast.stream_ctx.conn_cancel.clone();
                        *delay = Some(Box::pin(async move {
                            cancellable_delay(dur, &mut pause_rx, start_epoch, &conn_cancel).await
                        }));
                    }
                    let delay_fut = delay.as_mut().expect("delay initialized");
                    match delay_fut.as_mut().poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(completed) => {
                            *delay = None;
                            if !completed {
                                if fast.stream_ctx.conn_cancel.is_cancelled() {
                                    let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                        SseMode::FastThrottle { fast, .. } => fast,
                                        _ => unreachable!(),
                                    };
                                    self.finalize_fast_cancelled(fast);
                                    continue;
                                }
                                fast.stream_ctx.ctx.passthrough = true;
                                let remaining = bytes.slice(*offset..);
                                let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                    SseMode::FastThrottle { fast, .. } => fast,
                                    _ => unreachable!(),
                                };
                                self.mode = SseMode::Fast(fast);
                                return Poll::Ready(Some(Ok(Frame::data(remaining))));
                            }
                            if fast.stream_ctx.conn_cancel.is_cancelled() {
                                let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                    SseMode::FastThrottle { fast, .. } => fast,
                                    _ => unreachable!(),
                                };
                                self.finalize_fast_cancelled(fast);
                                continue;
                            }
                            let end = (*offset + THROTTLE_STEP_BYTES).min(bytes.len());
                            let slice = bytes.slice(*offset..end);
                            *offset = end;
                            if *offset >= bytes.len() {
                                let fast = match mem::replace(&mut self.mode, SseMode::Done) {
                                    SseMode::FastThrottle { fast, .. } => fast,
                                    _ => unreachable!(),
                                };
                                self.mode = SseMode::Fast(fast);
                            }
                            return Poll::Ready(Some(Ok(Frame::data(slice))));
                        }
                    }
                }
                SseMode::TransitioningToSlow {
                    fast,
                    pending_chunk: _,
                    reply_rx,
                } => {
                    if fast.cancel_fut.as_mut().poll(cx).is_ready() {
                        let (fast, reply_rx) = match mem::replace(&mut self.mode, SseMode::Done) {
                            SseMode::TransitioningToSlow { fast, reply_rx, .. } => (fast, reply_rx),
                            _ => unreachable!(),
                        };
                        drop(reply_rx);
                        self.finalize_fast_cancelled(fast);
                        continue;
                    }
                    match Pin::new(reply_rx).poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(res) => {
                            let (fast, pending_chunk) =
                                match mem::replace(&mut self.mode, SseMode::Done) {
                                    SseMode::TransitioningToSlow {
                                        fast,
                                        pending_chunk,
                                        ..
                                    } => (fast, pending_chunk),
                                    _ => unreachable!(),
                                };
                            let initial_state = res.unwrap_or_else(|_| {
                                SseParserState::new(fast.stream_ctx.headers_at_s)
                            });
                            let (out_tx, out_rx) =
                                mpsc::channel::<Result<Frame<Bytes>, io::Error>>(64);
                            let FastSseState {
                                mut upstream_body,
                                cancel_fut: _,
                                stream_ctx,
                                timing_input,
                                record_id: _,
                                req_host,
                            } = *fast;
                            tokio::spawn(async move {
                                let mut decoder = IncrementalSseDecoder::Identity;
                                run_sse_stream_loop_with_state(
                                    &mut upstream_body,
                                    &mut decoder,
                                    stream_ctx,
                                    timing_input,
                                    &out_tx,
                                    req_host,
                                    Some((initial_state, pending_chunk)),
                                )
                                .await;
                            });
                            self.mode = SseMode::Slow { rx: out_rx };
                            continue;
                        }
                    }
                }
                SseMode::FlushingEof { flush_rx, .. } => match Pin::new(flush_rx).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(_) => {
                        self.mode = SseMode::Done;
                        return Poll::Ready(None);
                    }
                },
                SseMode::Slow { rx } => match rx.poll_recv(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(item)) => return Poll::Ready(Some(item)),
                    Poll::Ready(None) => {
                        self.mode = SseMode::Done;
                        return Poll::Ready(None);
                    }
                },
                SseMode::Done => return Poll::Ready(None),
            }
        }
    }
}

struct SseForwardStream {
    inner: Mutex<SseForwardInner>,
}

impl SseForwardStream {
    fn new(mode: SseMode) -> Self {
        Self {
            inner: Mutex::new(SseForwardInner { mode }),
        }
    }
}

impl Stream for SseForwardStream {
    type Item = Result<Frame<Bytes>, io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.get_mut().poll_next(cx)
    }
}

impl Drop for SseForwardStream {
    fn drop(&mut self) {
        self.inner.get_mut().on_drop();
    }
}

/// Spawn the incremental SSE stream forwarder & capture processor.
/// Uncompressed streams with no active scenario or matching `"event"` user rules forward frames
/// directly inside the downstream hyper task with zero extra task hops.
#[must_use]
pub fn spawn_sse_forwarding_stream(
    mut upstream_body: Incoming,
    mut decoder: IncrementalSseDecoder,
    stream_ctx: SseStreamContext,
    timing_input: TimingInput,
) -> ProxyBoxBody {
    let can_fast_path = if decoder.is_identity() && stream_ctx.ctx.scenario.is_none() {
        let flags = stream_ctx.gates.published().sse_fast_flags();
        if flags & SSE_FLAG_HAS_EVENT_RULES == 0 {
            true
        } else {
            let (paused, _) = stream_ctx.gates.current_pause_and_epoch();
            let snap = stream_ctx.gates.published().snapshot();
            !rules::user_rules_match(
                &snap.rules,
                paused,
                &stream_ctx.ctx,
                "event",
                &stream_ctx.req.method,
                &stream_ctx.req.url,
            )
        }
    } else {
        false
    };

    if can_fast_path {
        let record_id: Arc<str> = Arc::from(stream_ctx.ctx.flow_id.as_str());
        let req_host = stream_ctx.req.host();
        let cancel_fut = Box::pin(stream_ctx.conn_cancel.clone().cancelled_owned());
        let stream = SseForwardStream::new(SseMode::Fast(Box::new(FastSseState {
            upstream_body,
            cancel_fut,
            stream_ctx,
            timing_input,
            record_id,
            req_host,
        })));
        return BoxBody::new(StreamBody::new(stream));
    }

    let (out_tx, out_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(64);
    let req_host = stream_ctx.req.host();
    tokio::spawn(async move {
        run_sse_stream_loop_with_state(
            &mut upstream_body,
            &mut decoder,
            stream_ctx,
            timing_input,
            &out_tx,
            req_host,
            None,
        )
        .await;
    });

    BoxBody::new(StreamBody::new(SseForwardStream::new(SseMode::Slow {
        rx: out_rx,
    })))
}

/// Spawn Map Local SSE replay with optional `eventDelaysMs` + `delay-events` scenario timing.
#[must_use]
pub fn spawn_map_local_sse_stream(
    body_bytes: Vec<u8>,
    stream_ctx: SseStreamContext,
) -> ProxyBoxBody {
    let (out_tx, out_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(64);

    tokio::spawn(async move {
        let SseStreamContext {
            state: _,
            gates,
            write_queue,
            events_tx: _,
            mut ctx,
            req,
            resp,
            headers_at_s,
            start_epoch,
            conn_cancel,
            flow_hold,
        } = stream_ctx;
        let _flow_hold = flow_hold;
        let req_host = req.host();
        let mut pause_rx = gates.subscribe_pause();
        let mut parser = SseParser::new();
        let mut sequence = 0u64;
        let mut retained_bytes = 0usize;
        let mut capture_warning: Option<String> = None;
        let mut gap_stats = RunningGapStats::default();
        let mut diag = SseDiagnostics {
            headers_at: Some(headers_at_s),
            ..Default::default()
        };
        let delays = ctx.fixture_delays.clone().unwrap_or_default();
        let mut delay_iter = delays.into_iter();
        let pauses = Arc::new(Mutex::new(PauseAccumulator::default()));

        let (parsed, oversized_tail) = match parser.feed(&body_bytes, true) {
            Ok(ev) => (ev, None),
            Err(too_large) => (too_large.events, Some(too_large.raw)),
        };

        let mut aborted = false;
        for item in parsed {
            if conn_cancel.is_cancelled() || out_tx.is_closed() {
                gates.cancel_record(&ctx.flow_id, "Client disconnected");
                aborted = true;
                break;
            }
            let (paused_now, epoch_now) = gates.current_pause_and_epoch();
            if paused_now || epoch_now != start_epoch {
                ctx.passthrough = true;
            }
            if !item.dispatch {
                if !item.raw_bytes.is_empty()
                    && out_tx
                        .send(Ok(Frame::data(Bytes::from(item.raw_bytes))))
                        .await
                        .is_err()
                {
                    aborted = true;
                    break;
                }
                continue;
            }
            sequence += 1;
            let fixture_delay = delay_iter.next().unwrap_or(0);
            let received_s = storage::now_epoch_secs();
            let prev_at = diag.last_event_at.or(diag.headers_at);
            let gap_ms = prev_at.map(|p| ((received_s - p) * 1000.0).max(0.0));
            if let Some(g) = gap_ms {
                diag.gap_stats = Some(gap_stats.add(g));
            }
            diag.first_event_at.get_or_insert(received_s);
            diag.last_event_at = Some(received_s);
            diag.event_count = sequence;
            diag.event_bytes = Some(diag.event_bytes.unwrap_or(0) + item.raw_bytes.len() as u64);

            let is_context_event = item
                .event
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case("context"));
            let shared = SseEventShared {
                gates: &gates,
                req: &req,
                req_host: &req_host,
                resp: &resp,
                pauses: &pauses,
                start_epoch,
                conn_cancel: &conn_cancel,
                out_tx: &out_tx,
            };
            let outcome = process_single_sse_event(
                item,
                SseEventTiming {
                    sequence,
                    received_s,
                    gap_ms,
                },
                &shared,
                &mut ctx,
                &mut pause_rx,
                None,
            )
            .await;

            match outcome {
                EventProcessOutcome::Ok {
                    wire_bytes,
                    retained_event,
                    forward,
                    mut bypassed,
                } => {
                    let scenario_delay = match ctx.scenario.as_ref() {
                        Some(sc)
                            if !bypassed && sc.action == "delay-events" && !is_context_event =>
                        {
                            sc.delay_ms
                        }
                        _ => 0,
                    };
                    let total_delay_ms = fixture_delay.saturating_add(scenario_delay);
                    if !bypassed
                        && total_delay_ms > 0
                        && !cancellable_delay(
                            Duration::from_millis(total_delay_ms as u64),
                            &mut pause_rx,
                            start_epoch,
                            &conn_cancel,
                        )
                        .await
                    {
                        if conn_cancel.is_cancelled() {
                            aborted = true;
                            break;
                        }
                        ctx.passthrough = true;
                        bypassed = true;
                    }

                    if !bypassed {
                        retained_bytes += wire_bytes.len();
                        if capture_warning.is_none() && retained_bytes > MAX_CAPTURE / 2 {
                            write_queue.append_sse_event_spilled(
                                ctx.flow_id.clone(),
                                retained_event,
                                sequence,
                                diag.clone(),
                                None,
                            );
                        } else {
                            let ev_to_store = capture_warning.is_none().then_some(retained_event);
                            write_queue.append_sse_event(
                                ctx.flow_id.clone(),
                                ev_to_store,
                                sequence,
                                diag.clone(),
                                capture_warning.clone(),
                            );
                        }
                    }

                    if forward {
                        let download_kbps = download_rate(&gates, &ctx, &req_host);
                        if !send_throttled_bytes(
                            &out_tx,
                            Bytes::from(wire_bytes),
                            download_kbps,
                            bypass_flag(bypassed),
                            &mut pause_rx,
                            start_epoch,
                            &conn_cancel,
                        )
                        .await
                        {
                            aborted = true;
                            break;
                        }
                    }

                    if ctx.disconnect_after_send && !bypassed {
                        diag.end_reason = Some(SseStatus::ProxyClosed.as_str().to_string());
                        let _ = out_tx
                            .send(Err(io::Error::other(
                                "Scenario disconnected after configured event count",
                            )))
                            .await;
                        write_queue.finalize_sse_record(FinalizeSseParams {
                            record_id: ctx.flow_id.clone(),
                            state: "error".to_string(),
                            status_code: Some(resp.status_code),
                            error: Some(
                                "Scenario disconnected after configured event count".to_string(),
                            ),
                            interruption_reason: None,
                            response: Some(resp.to_http_message()),
                            timings: None,
                            diagnostics: Some(diag),
                            ended_at: storage::now_epoch_secs(),
                        });
                        write_queue.flush().await;
                        return;
                    }
                }
                EventProcessOutcome::Failed(reason) => {
                    diag.end_reason = Some(SseStatus::ProxyClosed.as_str().to_string());
                    let _ = out_tx.send(Err(io::Error::other(reason.clone()))).await;
                    write_queue.finalize_sse_record(FinalizeSseParams {
                        record_id: ctx.flow_id.clone(),
                        state: "error".to_string(),
                        status_code: Some(resp.status_code),
                        error: Some(reason),
                        interruption_reason: None,
                        response: Some(resp.to_http_message()),
                        timings: None,
                        diagnostics: Some(diag),
                        ended_at: storage::now_epoch_secs(),
                    });
                    write_queue.flush().await;
                    return;
                }
            }
        }

        if let Some(raw_tail) = oversized_tail {
            capture_warning = Some(SSE_OVERSIZED_WARNING.to_string());
            write_queue.append_sse_event(
                ctx.flow_id.clone(),
                None,
                sequence,
                diag.clone(),
                capture_warning.clone(),
            );
            if !aborted && !raw_tail.is_empty() {
                let (p_now, _) = gates.current_pause_and_epoch();
                let download_kbps = download_rate(&gates, &ctx, &req_host);
                if !send_throttled_bytes(
                    &out_tx,
                    Bytes::from(raw_tail),
                    download_kbps,
                    bypass_flag(ctx.bypass_rules(p_now)),
                    &mut pause_rx,
                    start_epoch,
                    &conn_cancel,
                )
                .await
                {
                    aborted = true;
                }
            }
        }

        diag.end_reason = Some(
            if aborted {
                SseStatus::ClientClosed.as_str()
            } else {
                SseStatus::ServerClosed.as_str()
            }
            .to_string(),
        );
        write_queue.finalize_sse_record(FinalizeSseParams {
            record_id: ctx.flow_id.clone(),
            state: if aborted { "error" } else { "complete" }.to_string(),
            status_code: Some(resp.status_code),
            error: aborted.then(|| "Client disconnected".to_string()),
            interruption_reason: None,
            response: Some(resp.to_http_message()),
            timings: None,
            diagnostics: Some(diag),
            ended_at: storage::now_epoch_secs(),
        });
        write_queue.flush().await;
    });

    receiver_to_box_body(out_rx)
}

fn trim_already_forwarded(bytes: Vec<u8>, already_forwarded: &mut usize) -> Bytes {
    if *already_forwarded == 0 {
        return Bytes::from(bytes);
    }
    let skip = (*already_forwarded).min(bytes.len());
    *already_forwarded -= skip;
    Bytes::from(bytes).slice(skip..)
}

async fn run_sse_stream_loop_with_state(
    upstream_body: &mut Incoming,
    decoder: &mut IncrementalSseDecoder,
    stream_ctx: SseStreamContext,
    mut timing_input: TimingInput,
    out_tx: &mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
    req_host: String,
    initial_transition: Option<(SseParserState, Bytes)>,
) {
    let SseStreamContext {
        state: _,
        gates,
        write_queue,
        events_tx: _,
        mut ctx,
        req,
        resp,
        headers_at_s,
        start_epoch,
        conn_cancel,
        flow_hold,
    } = stream_ctx;
    let _flow_hold = flow_hold;
    let mut pause_rx = gates.subscribe_pause();
    let (
        mut parser,
        mut sequence,
        mut retained_bytes,
        mut capture_warning,
        mut gap_stats,
        mut diag,
        mut pending_first_chunk,
        mut already_forwarded,
    ) = match initial_transition {
        Some((st, pending_chunk)) => {
            let buffered = st.parser.as_ref().map_or(0, SseParser::buffered_len);
            (
                st.parser,
                st.sequence,
                st.retained_bytes,
                st.capture_warning,
                st.gap_stats,
                st.diagnostics,
                Some(pending_chunk),
                buffered,
            )
        }
        None => (
            Some(SseParser::new()),
            0u64,
            0usize,
            None,
            RunningGapStats::default(),
            SseDiagnostics {
                headers_at: Some(headers_at_s),
                ..Default::default()
            },
            None,
            0usize,
        ),
    };
    let mut paused_queue: PausedSseQueue<Bytes> = PausedSseQueue::new();
    let mut upstream_eof = false;
    let pauses = Arc::new(Mutex::new(PauseAccumulator::default()));

    loop {
        if conn_cancel.is_cancelled() || out_tx.is_closed() {
            gates.cancel_record(&ctx.flow_id, "Client disconnected");
            diag.end_reason = Some(SseStatus::ClientClosed.as_str().to_string());
            finalize_and_flush(
                &write_queue,
                &ctx,
                &resp,
                &mut timing_input,
                &pauses,
                SseFinalStatus {
                    state: "error",
                    error: Some("Client disconnected".to_string()),
                    diagnostics: Some(diag),
                },
            )
            .await;
            return;
        }

        let (chunk_opt, is_end) = if let Some(first) = pending_first_chunk.take() {
            (Some(first), false)
        } else if let Some(queued) = paused_queue.pop() {
            (Some(queued), false)
        } else if upstream_eof {
            (Some(Bytes::new()), true)
        } else {
            let next_frame = loop {
                let can_watch_pause = parser.is_some();
                tokio::select! {
                    _ = conn_cancel.cancelled() => {
                        gates.cancel_record(&ctx.flow_id, "Client disconnected");
                        diag.end_reason = Some(SseStatus::ClientClosed.as_str().to_string());
                        finalize_and_flush(
                            &write_queue,
                            &ctx,
                            &resp,
                            &mut timing_input,
                            &pauses,
                            SseFinalStatus {
                                state: "error",
                                error: Some("Client disconnected".to_string()),
                                diagnostics: Some(diag),
                            },
                        )
                        .await;
                        return;
                    }
                    _ = out_tx.closed() => {
                        gates.cancel_record(&ctx.flow_id, "Client disconnected");
                        diag.end_reason = Some(SseStatus::ClientClosed.as_str().to_string());
                        finalize_and_flush(
                            &write_queue,
                            &ctx,
                            &resp,
                            &mut timing_input,
                            &pauses,
                            SseFinalStatus {
                                state: "error",
                                error: Some("Client disconnected".to_string()),
                                diagnostics: Some(diag),
                            },
                        )
                        .await;
                        return;
                    }
                    res = pause_rx.changed(), if can_watch_pause => {
                        if res.is_err() {
                            break Ok(None);
                        }
                        let (p, e) = *pause_rx.borrow();
                        if (p || e != start_epoch) && let Some(mut p_obj) = parser.take() {
                            ctx.passthrough = true;
                            let buffered = trim_already_forwarded(
                                p_obj.drain_buffered_raw(),
                                &mut already_forwarded,
                            );
                            if !buffered.is_empty()
                                && out_tx
                                    .send(Ok(Frame::data(buffered)))
                                    .await
                                    .is_err()
                            {
                                return;
                            }
                        }
                    }
                    frame = read_next_data_frame(upstream_body) => break frame,
                }
            };

            match next_frame {
                Ok(Some(data)) => (Some(data), false),
                Ok(None) => {
                    upstream_eof = true;
                    (Some(Bytes::new()), true)
                }
                Err(err_msg) => {
                    diag.end_reason =
                        Some(SseStatus::classify_end(Some(&err_msg)).as_str().to_string());
                    let _ = out_tx.send(Err(io::Error::other(err_msg.clone()))).await;
                    finalize_and_flush(
                        &write_queue,
                        &ctx,
                        &resp,
                        &mut timing_input,
                        &pauses,
                        SseFinalStatus {
                            state: "error",
                            error: Some(err_msg),
                            diagnostics: Some(diag),
                        },
                    )
                    .await;
                    return;
                }
            }
        };

        let data = chunk_opt.unwrap_or_default();

        // Check if capture was paused mid-stream: flush buffered raw partial frame and disable parser.
        let (paused_now, epoch_now) = gates.current_pause_and_epoch();
        if paused_now || epoch_now != start_epoch {
            ctx.passthrough = true;
        }
        if ctx.bypass_rules(paused_now)
            && let Some(mut p) = parser.take()
        {
            let buffered = trim_already_forwarded(p.drain_buffered_raw(), &mut already_forwarded);
            if !buffered.is_empty() && out_tx.send(Ok(Frame::data(buffered))).await.is_err() {
                return;
            }
        }

        let mut identity_pending = matches!(decoder, IncrementalSseDecoder::Identity);
        if let IncrementalSseDecoder::Compressed { input, .. } = decoder
            && input
                .send(sse::SseDecodeInput {
                    data: data.to_vec(),
                    end: is_end,
                })
                .await
                .is_err()
        {
            inner_decoder_error(
                &write_queue,
                &ctx,
                &resp,
                &mut timing_input,
                &pauses,
                &mut diag,
                out_tx,
                "SSE decoder stopped".to_string(),
            )
            .await;
            return;
        }

        loop {
            let (step, step_end): (Bytes, bool) = match decoder {
                IncrementalSseDecoder::Identity => {
                    if !identity_pending {
                        break;
                    }
                    identity_pending = false;
                    (data.clone(), is_end)
                }
                IncrementalSseDecoder::Compressed { output, .. } => match output.recv().await {
                    Some(sse::SseDecodeOutput::Chunk(step)) => (Bytes::from(step), false),
                    Some(sse::SseDecodeOutput::InputComplete) if is_end => (Bytes::new(), true),
                    Some(sse::SseDecodeOutput::InputComplete) => break,
                    Some(sse::SseDecodeOutput::Error(msg)) => {
                        inner_decoder_error(
                            &write_queue,
                            &ctx,
                            &resp,
                            &mut timing_input,
                            &pauses,
                            &mut diag,
                            out_tx,
                            msg,
                        )
                        .await;
                        return;
                    }
                    None => {
                        inner_decoder_error(
                            &write_queue,
                            &ctx,
                            &resp,
                            &mut timing_input,
                            &pauses,
                            &mut diag,
                            out_tx,
                            "SSE decoder stopped".to_string(),
                        )
                        .await;
                        return;
                    }
                },
            };

            let (paused_step, epoch_step) = gates.current_pause_and_epoch();
            if paused_step || epoch_step != start_epoch {
                ctx.passthrough = true;
            }
            if ctx.bypass_rules(paused_step)
                && let Some(mut p) = parser.take()
            {
                let buffered =
                    trim_already_forwarded(p.drain_buffered_raw(), &mut already_forwarded);
                if !buffered.is_empty() && out_tx.send(Ok(Frame::data(buffered))).await.is_err() {
                    return;
                }
            }

            let Some(p) = parser.as_mut() else {
                if !step.is_empty() {
                    let download_kbps = download_rate(&gates, &ctx, &req_host);
                    if !send_throttled_bytes(
                        out_tx,
                        step,
                        download_kbps,
                        bypass_flag(ctx.bypass_rules(paused_step)),
                        &mut pause_rx,
                        start_epoch,
                        &conn_cancel,
                    )
                    .await
                    {
                        return;
                    }
                }
                if step_end {
                    break;
                }
                continue;
            };

            let (parsed_events, oversized_tail) = match p.feed(&step, step_end) {
                Ok(evs) => (evs, None),
                Err(too_large) => {
                    let has_event_rules =
                        gates.published().sse_fast_flags() & SSE_FLAG_HAS_EVENT_RULES != 0 && {
                            let rules_snap = gates.published().snapshot();
                            rules::user_rules_match(
                                &rules_snap.rules,
                                paused_step,
                                &ctx,
                                "event",
                                &req.method,
                                &req.url,
                            )
                        };
                    if has_event_rules {
                        let msg = concat!(
                            "SSE event exceeds 8 MiB event-editing limit; ",
                            "disable matching event rules to stream larger events"
                        )
                        .to_string();
                        diag.end_reason = Some(SseStatus::ProxyClosed.as_str().to_string());
                        let _ = out_tx.send(Err(io::Error::other(msg.clone()))).await;
                        finalize_and_flush(
                            &write_queue,
                            &ctx,
                            &resp,
                            &mut timing_input,
                            &pauses,
                            SseFinalStatus {
                                state: "error",
                                error: Some(msg),
                                diagnostics: Some(diag),
                            },
                        )
                        .await;
                        return;
                    }
                    parser = None;
                    capture_warning = Some(SSE_OVERSIZED_WARNING.to_string());
                    (too_large.events, Some(too_large.raw))
                }
            };

            for item in parsed_events {
                if !item.dispatch {
                    let to_send = trim_already_forwarded(item.raw_bytes, &mut already_forwarded);
                    if !to_send.is_empty() {
                        let (p_now, _) = gates.current_pause_and_epoch();
                        let download_kbps = download_rate(&gates, &ctx, &req_host);
                        if !send_throttled_bytes(
                            out_tx,
                            to_send,
                            download_kbps,
                            bypass_flag(ctx.bypass_rules(p_now)),
                            &mut pause_rx,
                            start_epoch,
                            &conn_cancel,
                        )
                        .await
                        {
                            return;
                        }
                    }
                    continue;
                }

                sequence += 1;
                let received_s = storage::now_epoch_secs();
                let prev_at = diag.last_event_at.or(diag.headers_at);
                let gap_ms = prev_at.map(|p| ((received_s - p) * 1000.0).max(0.0));
                if let Some(g) = gap_ms {
                    diag.gap_stats = Some(gap_stats.add(g));
                }
                diag.first_event_at.get_or_insert(received_s);
                diag.last_event_at = Some(received_s);
                diag.event_count = sequence;
                diag.event_bytes =
                    Some(diag.event_bytes.unwrap_or(0) + item.raw_bytes.len() as u64);

                if already_forwarded > 0 {
                    let (p_now, _) = gates.current_pause_and_epoch();
                    let bypassed = ctx.bypass_rules(p_now);
                    let download_kbps = download_rate(&gates, &ctx, &req_host);
                    let deferred = ctx.fixture_delays.as_ref().is_some_and(|d| !d.is_empty())
                        || download_kbps > 0;
                    if !bypassed {
                        retained_bytes += item.raw_bytes.len();
                        let built_event = item.to_sse_event(
                            sequence,
                            Some(received_s),
                            gap_ms,
                            Some(true),
                            Some(storage::now_epoch_secs()),
                            Some(deferred),
                        );
                        if capture_warning.is_none() && retained_bytes > MAX_CAPTURE / 2 {
                            write_queue.append_sse_event_spilled(
                                ctx.flow_id.clone(),
                                built_event,
                                sequence,
                                diag.clone(),
                                None,
                            );
                        } else {
                            let ev_to_store = capture_warning.is_none().then_some(built_event);
                            write_queue.append_sse_event(
                                ctx.flow_id.clone(),
                                ev_to_store,
                                sequence,
                                diag.clone(),
                                capture_warning.clone(),
                            );
                        }
                    }
                    let tail = trim_already_forwarded(item.raw_bytes, &mut already_forwarded);
                    if !tail.is_empty()
                        && !send_throttled_bytes(
                            out_tx,
                            tail,
                            download_kbps,
                            bypass_flag(bypassed),
                            &mut pause_rx,
                            start_epoch,
                            &conn_cancel,
                        )
                        .await
                    {
                        return;
                    }
                    continue;
                }

                let shared = SseEventShared {
                    gates: &gates,
                    req: &req,
                    req_host: &req_host,
                    resp: &resp,
                    pauses: &pauses,
                    start_epoch,
                    conn_cancel: &conn_cancel,
                    out_tx,
                };
                let outcome = process_single_sse_event(
                    item,
                    SseEventTiming {
                        sequence,
                        received_s,
                        gap_ms,
                    },
                    &shared,
                    &mut ctx,
                    &mut pause_rx,
                    Some((upstream_body, &mut paused_queue, &mut upstream_eof)),
                )
                .await;

                match outcome {
                    EventProcessOutcome::Ok {
                        wire_bytes,
                        retained_event,
                        forward,
                        bypassed,
                    } => {
                        if !bypassed {
                            retained_bytes += wire_bytes.len();
                            if capture_warning.is_none() && retained_bytes > MAX_CAPTURE / 2 {
                                write_queue.append_sse_event_spilled(
                                    ctx.flow_id.clone(),
                                    retained_event,
                                    sequence,
                                    diag.clone(),
                                    None,
                                );
                            } else {
                                let ev_to_store =
                                    capture_warning.is_none().then_some(retained_event);
                                write_queue.append_sse_event(
                                    ctx.flow_id.clone(),
                                    ev_to_store,
                                    sequence,
                                    diag.clone(),
                                    capture_warning.clone(),
                                );
                            }
                        }

                        if forward {
                            let download_kbps = download_rate(&gates, &ctx, &req_host);
                            if !send_throttled_bytes(
                                out_tx,
                                Bytes::from(wire_bytes),
                                download_kbps,
                                bypass_flag(bypassed),
                                &mut pause_rx,
                                start_epoch,
                                &conn_cancel,
                            )
                            .await
                            {
                                return;
                            }
                        }

                        if ctx.disconnect_after_send && !bypassed {
                            let msg =
                                "Scenario disconnected after configured event count".to_string();
                            diag.end_reason = Some(SseStatus::ProxyClosed.as_str().to_string());
                            let _ = out_tx.send(Err(io::Error::other(msg.clone()))).await;
                            finalize_and_flush(
                                &write_queue,
                                &ctx,
                                &resp,
                                &mut timing_input,
                                &pauses,
                                SseFinalStatus {
                                    state: "error",
                                    error: Some(msg),
                                    diagnostics: Some(diag),
                                },
                            )
                            .await;
                            return;
                        }
                    }
                    EventProcessOutcome::Failed(reason) => {
                        diag.end_reason = Some(SseStatus::ProxyClosed.as_str().to_string());
                        let _ = out_tx.send(Err(io::Error::other(reason.clone()))).await;
                        finalize_and_flush(
                            &write_queue,
                            &ctx,
                            &resp,
                            &mut timing_input,
                            &pauses,
                            SseFinalStatus {
                                state: "error",
                                error: Some(reason),
                                diagnostics: Some(diag),
                            },
                        )
                        .await;
                        return;
                    }
                }
            }

            if let Some(raw_tail) = oversized_tail {
                write_queue.append_sse_event(
                    ctx.flow_id.clone(),
                    None,
                    sequence,
                    diag.clone(),
                    capture_warning.clone(),
                );
                let tail = trim_already_forwarded(raw_tail, &mut already_forwarded);
                if !tail.is_empty() {
                    let (p_now, _) = gates.current_pause_and_epoch();
                    let download_kbps = download_rate(&gates, &ctx, &req_host);
                    if !send_throttled_bytes(
                        out_tx,
                        tail,
                        download_kbps,
                        bypass_flag(ctx.bypass_rules(p_now)),
                        &mut pause_rx,
                        start_epoch,
                        &conn_cancel,
                    )
                    .await
                    {
                        return;
                    }
                }
            }
            if step_end {
                break;
            }
        }

        if is_end {
            break;
        }
    }

    diag.end_reason = Some(SseStatus::ServerClosed.as_str().to_string());
    finalize_and_flush(
        &write_queue,
        &ctx,
        &resp,
        &mut timing_input,
        &pauses,
        SseFinalStatus {
            state: "complete",
            error: None,
            diagnostics: Some(diag),
        },
    )
    .await;
}

async fn inner_decoder_error(
    write_queue: &RecordWriteQueue,
    ctx: &FlowRuleContext,
    resp: &RuleResponse,
    timing: &mut TimingInput,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    diag: &mut SseDiagnostics,
    out_tx: &mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
    msg: String,
) {
    diag.end_reason = Some(SseStatus::Error.as_str().to_string());
    let _ = out_tx.send(Err(io::Error::other(msg.clone()))).await;
    finalize_and_flush(
        write_queue,
        ctx,
        resp,
        timing,
        pauses,
        SseFinalStatus {
            state: "error",
            error: Some(msg),
            diagnostics: Some(diag.clone()),
        },
    )
    .await;
}

fn bypass_flag(bypassed: bool) -> ThrottleBypass {
    if bypassed {
        ThrottleBypass::Bypassed
    } else {
        ThrottleBypass::Active
    }
}

struct SseEventTiming {
    sequence: u64,
    received_s: f64,
    gap_ms: Option<f64>,
}

struct SseEventShared<'a> {
    gates: &'a Arc<GateManager>,
    req: &'a RuleRequest,
    req_host: &'a str,
    resp: &'a RuleResponse,
    pauses: &'a Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    conn_cancel: &'a CancellationToken,
    out_tx: &'a mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
}

struct SseFinalStatus {
    state: &'static str,
    error: Option<String>,
    diagnostics: Option<SseDiagnostics>,
}

enum EventProcessOutcome {
    Ok {
        wire_bytes: Vec<u8>,
        retained_event: SseEvent,
        forward: bool,
        bypassed: bool,
    },
    Failed(String),
}

async fn process_single_sse_event(
    item: ParsedSseEvent,
    timing: SseEventTiming,
    shared: &SseEventShared<'_>,
    ctx: &mut FlowRuleContext,
    pause_rx: &mut watch::Receiver<(bool, u64)>,
    mut stream_pump: Option<(&mut Incoming, &mut PausedSseQueue<Bytes>, &mut bool)>,
) -> EventProcessOutcome {
    use base64::Engine as _;

    let SseEventTiming {
        sequence,
        received_s,
        gap_ms,
    } = timing;
    let SseEventShared {
        gates,
        req,
        req_host,
        resp,
        pauses,
        start_epoch,
        conn_cancel,
        out_tx,
    } = *shared;

    let (paused_now, epoch_now) = gates.current_pause_and_epoch();
    if paused_now || epoch_now != start_epoch {
        ctx.passthrough = true;
    }
    let bypassed_start = ctx.bypass_rules(paused_now);

    let scenario_decision = scenarios::on_event(
        ctx.scenario.as_ref(),
        bypassed_start,
        ctx.map_local_id.as_deref(),
        item.event.as_deref(),
        sequence,
    );
    if scenario_decision.disconnect_after {
        ctx.disconnect_after_send = true;
    }
    if scenario_decision.delay_ms > 0
        && !bypassed_start
        && !cancellable_delay(
            Duration::from_millis(scenario_decision.delay_ms as u64),
            pause_rx,
            start_epoch,
            conn_cancel,
        )
        .await
    {
        if conn_cancel.is_cancelled() {
            return EventProcessOutcome::Failed("Client disconnected".to_string());
        }
        ctx.passthrough = true;
    }

    let (paused_before_rules, epoch_before_rules) = gates.current_pause_and_epoch();
    if paused_before_rules || epoch_before_rules != start_epoch {
        ctx.passthrough = true;
    }
    let maybe_rules = if !ctx.bypass_rules(paused_before_rules)
        && gates.published().sse_fast_flags() & SSE_FLAG_HAS_EVENT_RULES != 0
    {
        let rules_snap = gates.published().snapshot().rules.clone();
        if rules::user_rules_match(
            &rules_snap,
            paused_before_rules,
            ctx,
            "event",
            &req.method,
            &req.url,
        ) {
            Some(rules_snap)
        } else {
            None
        }
    } else {
        None
    };

    let (wire_bytes, mut final_event, raw_text) = if let Some(rules_snap) = maybe_rules {
        let base_event = SseEvent {
            event: item.event,
            data: item.data,
            id: item.id,
            retry: item.retry,
            raw: None,
            raw_base64: None,
            dispatch: Some(item.dispatch),
            sequence,
            received_at: None,
            gap_ms: None,
            forwarded: None,
            forwarded_at: None,
            processed_at: None,
            timing_deferred: None,
            extra: Default::default(),
        };
        let original_val = match serde_json::to_value(&base_event) {
            Ok(v) => v,
            Err(e) => return EventProcessOutcome::Failed(e.to_string()),
        };
        let mut ctx_clone = ctx.clone();
        let req_clone = req.clone();
        let resp_clone = resp.clone();
        let gates_clone = Arc::clone(gates);
        let pauses_clone = Arc::clone(pauses);
        let flow_id = ctx.flow_id.clone();

        let mut handle = task::spawn_blocking(move || {
            let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
            let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
            let res = rules::process_user_rules(
                &rules_snap,
                &|| gates_clone.current_pause_and_epoch(),
                &mut ctx_clone,
                "event",
                &req_clone,
                Some(&resp_clone),
                original_val.clone(),
                Some(script_exec),
                Some(&gate_handler),
            );
            res.map(|v| (v, ctx_clone))
        });

        let edited_res = loop {
            if let Some((ref mut incoming, ref mut pqueue, ref mut eof)) = stream_pump {
                if !**eof {
                    tokio::select! {
                        res = &mut handle => break res,
                        _ = conn_cancel.cancelled() => {
                            gates.cancel_record(&flow_id, "Client disconnected");
                            return EventProcessOutcome::Failed("Client disconnected".to_string());
                        }
                        _ = out_tx.closed() => {
                            gates.cancel_record(&flow_id, "Client disconnected");
                            return EventProcessOutcome::Failed("Client disconnected".to_string());
                        }
                        frame = read_next_data_frame(incoming) => {
                            match frame {
                                Ok(Some(bytes)) => {
                                    if let Err(limit_msg) = pqueue.push(bytes.clone(), bytes.len()) {
                                        gates.cancel_record(&flow_id, limit_msg);
                                        return EventProcessOutcome::Failed(limit_msg.to_string());
                                    }
                                }
                                Ok(None) => {
                                    **eof = true;
                                }
                                Err(_) => {
                                    let msg = "Peer disconnected while paused";
                                    gates.cancel_record(&flow_id, msg);
                                    return EventProcessOutcome::Failed(msg.to_string());
                                }
                            }
                        }
                    }
                } else {
                    tokio::select! {
                        res = &mut handle => break res,
                        _ = conn_cancel.cancelled() => {
                            gates.cancel_record(&flow_id, "Client disconnected");
                            return EventProcessOutcome::Failed("Client disconnected".to_string());
                        }
                        _ = out_tx.closed() => {
                            gates.cancel_record(&flow_id, "Client disconnected");
                            return EventProcessOutcome::Failed("Client disconnected".to_string());
                        }
                    }
                }
            } else {
                tokio::select! {
                    res = &mut handle => break res,
                    _ = conn_cancel.cancelled() => {
                        gates.cancel_record(&flow_id, "Client disconnected");
                        return EventProcessOutcome::Failed("Client disconnected".to_string());
                    }
                    _ = out_tx.closed() => {
                        gates.cancel_record(&flow_id, "Client disconnected");
                        return EventProcessOutcome::Failed("Client disconnected".to_string());
                    }
                }
            }
        };

        let edited_event = match edited_res {
            Ok(Ok((edited_val, updated_ctx))) => {
                *ctx = updated_ctx;
                let (paused_after, epoch_after) = gates.current_pause_and_epoch();
                if paused_after || epoch_after != start_epoch {
                    ctx.passthrough = true;
                }
                if !ctx.bypass_rules(paused_after) && epoch_after == start_epoch {
                    match serde_json::from_value::<SseEvent>(edited_val) {
                        Ok(ev) => Some(ev),
                        Err(e) => return EventProcessOutcome::Failed(e.to_string()),
                    }
                } else {
                    None
                }
            }
            Ok(Err(err)) => return EventProcessOutcome::Failed(err.to_string()),
            Err(join_err) => return EventProcessOutcome::Failed(join_err.to_string()),
        };

        match edited_event {
            Some(ev) if !wire_fields_equal(&base_event, &ev) => {
                let bytes = match sse::serialize_sse_event(&ev) {
                    Ok(b) => b,
                    Err(e) => return EventProcessOutcome::Failed(e.to_string()),
                };
                let text = String::from_utf8_lossy(&bytes).into_owned();
                (bytes, ev, text)
            }
            Some(ev) => (item.raw_bytes, ev, item.raw),
            None => (item.raw_bytes, base_event, item.raw),
        }
    } else {
        let ev = SseEvent {
            event: item.event,
            data: item.data,
            id: item.id,
            retry: item.retry,
            raw: None,
            raw_base64: None,
            dispatch: Some(item.dispatch),
            sequence,
            received_at: None,
            gap_ms: None,
            forwarded: None,
            forwarded_at: None,
            processed_at: None,
            timing_deferred: None,
            extra: Default::default(),
        };
        (item.raw_bytes, ev, item.raw)
    };

    let (paused_final, _) = gates.current_pause_and_epoch();
    let bypassed = ctx.bypass_rules(paused_final);
    let raw_base64 = if raw_text.as_bytes() != wire_bytes.as_slice() {
        Some(base64::engine::general_purpose::STANDARD.encode(&wire_bytes))
    } else {
        None
    };

    let deferred = ctx.fixture_delays.as_ref().is_some_and(|d| !d.is_empty())
        || download_rate(gates, ctx, req_host) > 0;

    final_event.sequence = sequence;
    final_event.dispatch = Some(true);
    final_event.received_at = Some(received_s);
    final_event.gap_ms = gap_ms;
    final_event.forwarded = Some(scenario_decision.forward);
    final_event.processed_at = Some(storage::now_epoch_secs());
    final_event.timing_deferred = Some(deferred);
    final_event.raw = Some(raw_text);
    final_event.raw_base64 = raw_base64;

    EventProcessOutcome::Ok {
        wire_bytes,
        retained_event: final_event,
        forward: scenario_decision.forward,
        bypassed,
    }
}

fn wire_fields_equal(a: &SseEvent, b: &SseEvent) -> bool {
    a.event == b.event && a.data == b.data && a.id == b.id && a.retry == b.retry
}

fn download_rate(gates: &GateManager, ctx: &FlowRuleContext, req_host: &str) -> u64 {
    let published = gates.published();
    if published.sse_fast_flags() & SSE_FLAG_NETWORK_ENABLED == 0 {
        return 0;
    }
    let (paused, _) = published.pause_and_epoch();
    let cfg = published.snapshot();
    rules::network_for(&cfg.traffic_tools.network, paused, ctx, req_host)
        .map(|n| n.download_kbps)
        .unwrap_or(0)
}

async fn read_next_data_frame(body: &mut Incoming) -> Result<Option<Bytes>, String> {
    use hyper::body::Body as _;

    loop {
        let next = future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await;
        match next {
            None => return Ok(None),
            Some(Err(err)) => return Err(err.to_string()),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data()
                    && !data.is_empty()
                {
                    return Ok(Some(data));
                }
            }
        }
    }
}

fn build_sse_timings(
    ctx: &FlowRuleContext,
    timing_input: &mut TimingInput,
    pauses: Option<&Mutex<PauseAccumulator>>,
    ended_at: f64,
) -> Option<TimingBreakdown> {
    timing_input.response_end_s = Some(ended_at);
    let (extra_req_ms, extra_resp_ms) = pauses
        .map(|p| {
            let g = *p.lock();
            (g.request_ms, g.response_ms)
        })
        .unwrap_or((0.0, 0.0));
    timing_input.paused_request_ms = ctx.pauses.request_ms + extra_req_ms;
    timing_input.paused_response_ms = ctx.pauses.response_ms + extra_resp_ms;
    if ctx.map_local_id.is_some() {
        None
    } else {
        Some(timings::compute_timings(timing_input))
    }
}

async fn finalize_and_flush(
    write_queue: &RecordWriteQueue,
    ctx: &FlowRuleContext,
    resp: &RuleResponse,
    timing_input: &mut TimingInput,
    pauses: &Mutex<PauseAccumulator>,
    status: SseFinalStatus,
) {
    let ended_at = storage::now_epoch_secs();
    let timings = build_sse_timings(ctx, timing_input, Some(pauses), ended_at);

    write_queue.finalize_sse_record(FinalizeSseParams {
        record_id: ctx.flow_id.clone(),
        state: status.state.to_string(),
        status_code: Some(resp.status_code),
        error: status.error,
        interruption_reason: None,
        response: Some(resp.to_http_message()),
        timings,
        diagnostics: status.diagnostics,
        ended_at,
    });
    write_queue.flush().await;
}
