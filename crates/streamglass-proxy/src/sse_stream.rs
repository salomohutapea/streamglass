//! Incremental compressed SSE streaming & forwarding, bounded paused-event queues,
//! Map Local SSE timed replay, and ordered async write-behind persistence.

use std::any::Any;
use std::fmt::{self, Formatter};
use std::future;
use std::io;
use std::mem;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream;
use http_body_util::combinators::BoxBody;
use http_body_util::{Empty, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use parking_lot::Mutex;
use streamglass_core::{
    CaptureRecord, CoreError, EngineState, FlowRuleContext, HttpMessage, MAX_CAPTURE,
    ParsedSseEvent, PauseAccumulator, RuleRequest, RuleResponse, RunningGapStats, ScriptExecutor,
    SseDiagnostics, SseEvent, SseParser, SseStatus, TimingBreakdown, TimingInput, rules, scenarios,
    sse, storage, timings,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;

use crate::SharedProxyState;
use crate::events::ProxyEvent;
use crate::gates::{GateManager, PausedSseQueue};

/// Type-erased HTTP response/request body used throughout `streamglass-proxy`.
pub type ProxyBoxBody = BoxBody<Bytes, io::Error>;

const THROTTLE_STEP_BYTES: usize = 16 * 1024;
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
pub struct IncrementalSseDecoder {
    input: mpsc::Sender<sse::SseDecodeInput>,
    output: mpsc::Receiver<sse::SseDecodeOutput>,
}

impl IncrementalSseDecoder {
    /// Start the decoder with bounded input and output queues.
    pub fn from_content_encoding(encoding: Option<&str>) -> Result<Self, CoreError> {
        let (input, output) = sse::bounded_sse_decoder(encoding)?;
        Ok(Self { input, output })
    }
}

/// Build an empty `ProxyBoxBody`.
#[must_use]
pub fn empty_box_body() -> ProxyBoxBody {
    use http_body_util::BodyExt as _;

    Empty::new().map_err(|never| match never {}).boxed()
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
        event_count: u64,
        diagnostics: SseDiagnostics,
        capture_warning: Option<String>,
    },
    FinalizeSse(FinalizeSseParams),
    CancelPending {
        record_id: String,
        reason: String,
    },
    ForgetRecord(String),
    Flush(oneshot::Sender<()>),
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
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                let mut batch = vec![cmd];
                while let Ok(next) = rx.try_recv() {
                    let is_flush = matches!(next, WriteCmd::Flush(_));
                    batch.push(next);
                    if is_flush || batch.len() >= 128 {
                        break;
                    }
                }

                let state_clone = Arc::clone(&state);
                let events_clone = events_tx.clone();
                let flush_senders = task::spawn_blocking(move || {
                    apply_write_batch_owned(&state_clone, &events_clone, batch)
                })
                .await
                .unwrap_or_default();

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
        let _ = self.tx.send(WriteCmd::AppendSseEvent {
            record_id,
            event,
            event_count,
            diagnostics,
            capture_warning,
        });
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

    /// Wait until all previously enqueued writes have been committed.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(WriteCmd::Flush(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}

/// Clean single-pass batch executor that moves commands without extra clones.
fn apply_write_batch_owned(
    state: &SharedProxyState,
    events_tx: &broadcast::Sender<ProxyEvent>,
    batch: Vec<WriteCmd>,
) -> Vec<oneshot::Sender<()>> {
    let mut flush_senders = Vec::new();
    let mut iter = batch.into_iter().peekable();

    while let Some(cmd) = iter.next() {
        match cmd {
            WriteCmd::Flush(tx) => flush_senders.push(tx),
            WriteCmd::ForgetRecord(id) => {
                let mut guard = state.lock();
                let _ = guard.delete_records(Some(&id), None);
                let rev = guard.revision;
                drop(guard);
                let _ = events_tx.send(ProxyEvent::StateChanged { revision: rev });
            }
            WriteCmd::CancelPending { record_id, reason } => {
                let mut guard = state.lock();
                if let Some(mut rec) = guard.records.get(&record_id).cloned()
                    && rec.state == "pending"
                {
                    rec.state = "error".to_string();
                    if rec.error.is_none() {
                        rec.error = Some(reason);
                    }
                    if guard.save_record(rec).is_ok() {
                        let rev = guard.revision;
                        drop(guard);
                        let _ = events_tx.send(ProxyEvent::RecordUpdated {
                            id: record_id,
                            state: "error".to_string(),
                        });
                        let _ = events_tx.send(ProxyEvent::StateChanged { revision: rev });
                    }
                }
            }
            WriteCmd::SaveRecord(rec) => {
                let id = rec.id.clone();
                let rec_state = rec.state.clone();
                let mut guard = state.lock();
                if let Err(err) = guard.save_record(rec) {
                    tracing::warn!(record_id = %id, error = %err, "Write-behind save_record failed");
                } else {
                    let rev = guard.revision;
                    drop(guard);
                    let _ = events_tx.send(ProxyEvent::RecordUpdated {
                        id,
                        state: rec_state,
                    });
                    let _ = events_tx.send(ProxyEvent::StateChanged { revision: rev });
                }
            }
            WriteCmd::AppendSseEvent {
                record_id,
                event,
                event_count,
                diagnostics,
                capture_warning,
            } => {
                let mut merged_events = Vec::new();
                if let Some(ev) = event {
                    merged_events.push(ev);
                }
                let mut final_count = event_count;
                let mut final_diag = diagnostics;
                let mut final_warn = capture_warning;

                while let Some(WriteCmd::AppendSseEvent {
                    record_id: next_id, ..
                }) = iter.peek()
                {
                    if next_id != &record_id {
                        break;
                    }
                    if let Some(WriteCmd::AppendSseEvent {
                        event: next_ev,
                        event_count: next_cnt,
                        diagnostics: next_diag,
                        capture_warning: next_warn,
                        ..
                    }) = iter.next()
                    {
                        if let Some(ev) = next_ev {
                            merged_events.push(ev);
                        }
                        final_count = next_cnt;
                        final_diag = next_diag;
                        if next_warn.is_some() {
                            final_warn = next_warn;
                        }
                    }
                }

                let mut guard = state.lock();
                // Move the stored events into the updated record instead of cloning them, so an
                // append costs the same on the 5,000th event as on the first. The state lock is
                // held throughout, and the events are put back if nothing could be saved.
                let taken = guard.records.get_mut(&record_id).map(|stored| {
                    let events = mem::take(&mut stored.events);
                    let mut rec = stored.clone();
                    rec.events = events;
                    rec
                });
                if let Some(mut rec) = taken {
                    let prev_len = rec.events.len();
                    rec.event_count = final_count;
                    rec.sse_diagnostics = Some(final_diag);
                    if let Some(warn) = final_warn {
                        rec.capture_warning = Some(warn);
                    }
                    if rec.capture_warning.is_none() && !merged_events.is_empty() {
                        rec.events.extend(merged_events);
                    }
                    let rec_state = rec.state.clone();
                    let restore = |guard: &mut EngineState, mut events: Vec<SseEvent>| {
                        if let Some(stored) = guard.records.get_mut(&record_id) {
                            events.truncate(prev_len);
                            stored.events = events;
                        }
                    };
                    let saved = match guard.try_save_record(rec) {
                        Ok(()) => true,
                        Err((CoreError::Validation(_), mut rec)) if rec.events.len() > prev_len => {
                            rec.events.truncate(prev_len);
                            rec.capture_warning = Some(SSE_STORAGE_LIMIT_WARNING.to_string());
                            match guard.try_save_record(*rec) {
                                Ok(()) => true,
                                Err((_, rec)) => {
                                    restore(&mut guard, rec.events);
                                    false
                                }
                            }
                        }
                        Err((_, rec)) => {
                            restore(&mut guard, rec.events);
                            false
                        }
                    };
                    if saved {
                        let rev = guard.revision;
                        drop(guard);
                        let _ = events_tx.send(ProxyEvent::RecordUpdated {
                            id: record_id,
                            state: rec_state,
                        });
                        let _ = events_tx.send(ProxyEvent::StateChanged { revision: rev });
                    }
                }
            }
            WriteCmd::FinalizeSse(FinalizeSseParams {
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
                if let Some(mut rec) = guard.records.get(&record_id).cloned() {
                    if rec.state == "interrupted" {
                        continue;
                    }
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
                    if guard.save_record(rec).is_ok() {
                        let rev = guard.revision;
                        drop(guard);
                        let _ = events_tx.send(ProxyEvent::RecordUpdated {
                            id: record_id,
                            state: new_state,
                        });
                        let _ = events_tx.send(ProxyEvent::StateChanged { revision: rev });
                    }
                }
            }
        }
    }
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

/// Spawn the incremental compressed SSE stream forwarder & capture processor.
#[must_use]
pub fn spawn_sse_forwarding_stream(
    mut upstream_body: Incoming,
    mut decoder: IncrementalSseDecoder,
    stream_ctx: SseStreamContext,
    timing_input: TimingInput,
) -> ProxyBoxBody {
    let (out_tx, out_rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(64);

    tokio::spawn(async move {
        run_sse_stream_loop(
            &mut upstream_body,
            &mut decoder,
            stream_ctx,
            timing_input,
            &out_tx,
        )
        .await;
    });

    receiver_to_box_body(out_rx)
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
            state,
            gates,
            write_queue,
            events_tx,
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

            let shared = SseEventShared {
                state: &state,
                gates: &gates,
                req: &req,
                resp: &resp,
                pauses: &pauses,
                start_epoch,
                conn_cancel: &conn_cancel,
                out_tx: &out_tx,
            };
            let outcome = process_single_sse_event(
                &item,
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
                            if !bypassed
                                && sc.action == "delay-events"
                                && !item
                                    .event
                                    .as_deref()
                                    .is_some_and(|e| e.eq_ignore_ascii_case("context")) =>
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
                        let ev_to_store = if capture_warning.is_none() {
                            if retained_bytes > MAX_CAPTURE / 2 {
                                capture_warning = Some(SSE_STORAGE_LIMIT_WARNING.to_string());
                                None
                            } else {
                                Some(retained_event)
                            }
                        } else {
                            None
                        };
                        write_queue.append_sse_event(
                            ctx.flow_id.clone(),
                            ev_to_store,
                            sequence,
                            diag.clone(),
                            capture_warning.clone(),
                        );
                        let _ = events_tx.send(ProxyEvent::SseEvent {
                            record_id: ctx.flow_id.clone(),
                            sequence,
                        });
                    }

                    if forward {
                        let download_kbps = download_rate(&state, &ctx, &req);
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
                let download_kbps = download_rate(&state, &ctx, &req);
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

async fn run_sse_stream_loop(
    upstream_body: &mut Incoming,
    decoder: &mut IncrementalSseDecoder,
    stream_ctx: SseStreamContext,
    mut timing_input: TimingInput,
    out_tx: &mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
) {
    let SseStreamContext {
        state,
        gates,
        write_queue,
        events_tx,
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
    let mut parser: Option<SseParser> = Some(SseParser::new());
    let mut paused_queue: PausedSseQueue<Bytes> = PausedSseQueue::new();
    let mut upstream_eof = false;
    let mut sequence = 0u64;
    let mut retained_bytes = 0usize;
    let mut capture_warning: Option<String> = None;
    let mut gap_stats = RunningGapStats::default();
    let mut diag = SseDiagnostics {
        headers_at: Some(headers_at_s),
        ..Default::default()
    };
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

        let (chunk_opt, is_end) = if let Some(queued) = paused_queue.pop() {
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
                            let buffered = p_obj.drain_buffered_raw();
                            if !buffered.is_empty()
                                && out_tx
                                    .send(Ok(Frame::data(Bytes::from(buffered))))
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
            let buffered = p.drain_buffered_raw();
            if !buffered.is_empty()
                && out_tx
                    .send(Ok(Frame::data(Bytes::from(buffered))))
                    .await
                    .is_err()
            {
                return;
            }
        }

        if decoder
            .input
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
            let (step, step_end) = match decoder.output.recv().await {
                Some(sse::SseDecodeOutput::Chunk(step)) => (step, false),
                Some(sse::SseDecodeOutput::InputComplete) if is_end => (Vec::new(), true),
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
            };

            let (paused_step, epoch_step) = gates.current_pause_and_epoch();
            if paused_step || epoch_step != start_epoch {
                ctx.passthrough = true;
            }
            if ctx.bypass_rules(paused_step)
                && let Some(mut p) = parser.take()
            {
                let buffered = p.drain_buffered_raw();
                if !buffered.is_empty()
                    && out_tx
                        .send(Ok(Frame::data(Bytes::from(buffered))))
                        .await
                        .is_err()
                {
                    return;
                }
            }

            let Some(p) = parser.as_mut() else {
                if !step.is_empty() {
                    let download_kbps = download_rate(&state, &ctx, &req);
                    if !send_throttled_bytes(
                        out_tx,
                        Bytes::from(step),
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
                    let has_event_rules = {
                        let guard = state.lock();
                        !rules::matching_user_rules(
                            &guard.rules,
                            paused_step,
                            &ctx,
                            "event",
                            &req.method,
                            &req.url,
                        )
                        .is_empty()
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
                    if !item.raw_bytes.is_empty() {
                        let (p_now, _) = gates.current_pause_and_epoch();
                        let download_kbps = download_rate(&state, &ctx, &req);
                        if !send_throttled_bytes(
                            out_tx,
                            Bytes::from(item.raw_bytes),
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

                let shared = SseEventShared {
                    state: &state,
                    gates: &gates,
                    req: &req,
                    resp: &resp,
                    pauses: &pauses,
                    start_epoch,
                    conn_cancel: &conn_cancel,
                    out_tx,
                };
                let outcome = process_single_sse_event(
                    &item,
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
                            let ev_to_store = if capture_warning.is_none() {
                                if retained_bytes > MAX_CAPTURE / 2 {
                                    capture_warning = Some(SSE_STORAGE_LIMIT_WARNING.to_string());
                                    None
                                } else {
                                    Some(retained_event)
                                }
                            } else {
                                None
                            };
                            write_queue.append_sse_event(
                                ctx.flow_id.clone(),
                                ev_to_store,
                                sequence,
                                diag.clone(),
                                capture_warning.clone(),
                            );
                            let _ = events_tx.send(ProxyEvent::SseEvent {
                                record_id: ctx.flow_id.clone(),
                                sequence,
                            });
                        }

                        if forward {
                            let download_kbps = download_rate(&state, &ctx, &req);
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
                if !raw_tail.is_empty() {
                    let (p_now, _) = gates.current_pause_and_epoch();
                    let download_kbps = download_rate(&state, &ctx, &req);
                    if !send_throttled_bytes(
                        out_tx,
                        Bytes::from(raw_tail),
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
    state: &'a SharedProxyState,
    gates: &'a Arc<GateManager>,
    req: &'a RuleRequest,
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
    item: &ParsedSseEvent,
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
        state,
        gates,
        req,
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

    let base_event = SseEvent {
        event: item.event.clone(),
        data: item.data.clone(),
        id: item.id.clone(),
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

    let (paused_before_rules, epoch_before_rules) = gates.current_pause_and_epoch();
    if paused_before_rules || epoch_before_rules != start_epoch {
        ctx.passthrough = true;
    }
    let matching_rules_exist = {
        let guard = state.lock();
        !rules::matching_user_rules(
            &guard.rules,
            paused_before_rules,
            ctx,
            "event",
            &req.method,
            &req.url,
        )
        .is_empty()
    };

    let mut final_event = base_event.clone();
    if matching_rules_exist && !ctx.bypass_rules(paused_before_rules) {
        let rules_snap = state.lock().rules.clone();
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

        match edited_res {
            Ok(Ok((edited_val, updated_ctx))) => {
                *ctx = updated_ctx;
                let (paused_after, epoch_after) = gates.current_pause_and_epoch();
                if paused_after || epoch_after != start_epoch {
                    ctx.passthrough = true;
                }
                if !ctx.bypass_rules(paused_after) && epoch_after == start_epoch {
                    match serde_json::from_value::<SseEvent>(edited_val) {
                        Ok(ev) => final_event = ev,
                        Err(e) => return EventProcessOutcome::Failed(e.to_string()),
                    }
                }
            }
            Ok(Err(err)) => return EventProcessOutcome::Failed(err.to_string()),
            Err(join_err) => return EventProcessOutcome::Failed(join_err.to_string()),
        }
    }

    let wire_bytes = if wire_fields_equal(&base_event, &final_event) {
        item.raw_bytes.clone()
    } else {
        match sse::serialize_sse_event(&final_event) {
            Ok(b) => b,
            Err(e) => return EventProcessOutcome::Failed(e.to_string()),
        }
    };

    let (paused_final, _) = gates.current_pause_and_epoch();
    let bypassed = ctx.bypass_rules(paused_final);
    let raw_text = String::from_utf8_lossy(&wire_bytes).into_owned();
    let raw_base64 = if raw_text.as_bytes() != wire_bytes.as_slice() {
        Some(base64::engine::general_purpose::STANDARD.encode(&wire_bytes))
    } else {
        None
    };

    let deferred = ctx.fixture_delays.as_ref().is_some_and(|d| !d.is_empty())
        || download_rate(state, ctx, req) > 0;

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

fn download_rate(state: &SharedProxyState, ctx: &FlowRuleContext, req: &RuleRequest) -> u64 {
    let guard = state.lock();
    let paused = guard.settings.capture_paused;
    rules::network_for(&guard.traffic_tools.network, paused, ctx, &req.host())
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

async fn finalize_and_flush(
    write_queue: &RecordWriteQueue,
    ctx: &FlowRuleContext,
    resp: &RuleResponse,
    timing_input: &mut TimingInput,
    pauses: &Mutex<PauseAccumulator>,
    status: SseFinalStatus,
) {
    let ended_at = storage::now_epoch_secs();
    timing_input.response_end_s = Some(ended_at);
    let p = *pauses.lock();
    timing_input.paused_request_ms = ctx.pauses.request_ms + p.request_ms;
    timing_input.paused_response_ms = ctx.pauses.response_ms + p.response_ms;
    let timings = if ctx.map_local_id.is_some() {
        None
    } else {
        Some(timings::compute_timings(timing_input))
    };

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
