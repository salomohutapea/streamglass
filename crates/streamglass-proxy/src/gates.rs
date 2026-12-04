//! Async breakpoint gate coordinator (`GateManager`), pause/pass-through watcher,
//! bounded paused-stream queue, and in-process `ScriptSandbox` bridge.

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_core::{
    CoreError, CustomFieldScriptRequest, CustomFieldScriptRunner, DecodedGateEdit, FlowRuleContext,
    GateResolution, HmacApprovalStamp, HttpMessage, PauseAccumulator, PendingGate, PublishedConfig,
    RuleGateHandler, RuleRequest, RuleResponse, ScriptExecutionRequest, ScriptExecutionResult,
    ScriptExecutor, SseEvent, codecs, rules, security, sse, storage,
};
use streamglass_scripts::{
    CustomFieldContext, CustomFieldScriptRequest as SandboxFieldRequest, ScriptHook,
    ScriptRequest as SandboxScriptRequest, ScriptSandbox,
};
use tokio::sync::{broadcast, oneshot, watch};
use uuid::Uuid;

use crate::SharedProxyState;
use crate::events::ProxyEvent;

/// Maximum buffered byte count for a stream paused at an SSE event breakpoint (8 MiB).
pub const MAX_PAUSED_QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum buffered event/chunk count for a stream paused at an SSE event breakpoint.
pub const MAX_PAUSED_QUEUE_EVENTS: usize = 4096;

/// Bounded queue used when an SSE stream is paused at an event breakpoint
/// (`backend/engine.py:218-232`).
#[derive(Debug, Default)]
pub struct PausedSseQueue<T> {
    items: VecDeque<(T, usize)>,
    total_bytes: usize,
}

impl<T> PausedSseQueue<T> {
    /// Create an empty bounded paused-stream queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            items: VecDeque::new(),
            total_bytes: 0,
        }
    }

    /// Push a chunk into the paused queue, failing with a distinct limit reason if either
    /// the 8 MiB byte cap or the 4096-item count cap would be exceeded.
    pub fn push(&mut self, item: T, byte_len: usize) -> Result<(), &'static str> {
        let next_bytes = self.total_bytes.saturating_add(byte_len);
        if next_bytes > MAX_PAUSED_QUEUE_BYTES {
            self.items.clear();
            self.total_bytes = 0;
            return Err("Paused stream exceeded 8 MiB queue limit");
        }
        if self.items.len() >= MAX_PAUSED_QUEUE_EVENTS {
            self.items.clear();
            self.total_bytes = 0;
            return Err("Paused stream exceeded 4096 queued event limit");
        }
        self.total_bytes = next_bytes;
        self.items.push_back((item, byte_len));
        Ok(())
    }

    /// Pop the next queued chunk in FIFO order.
    pub fn pop(&mut self) -> Option<T> {
        let (item, byte_len) = self.items.pop_front()?;
        self.total_bytes = self.total_bytes.saturating_sub(byte_len);
        Some(item)
    }

    /// Return `true` when no paused chunks are buffered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Return the number of buffered chunks in the queue.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Return the total buffered byte size across all queued chunks.
    #[must_use]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Drop all queued chunks and reset the byte counter.
    pub fn clear(&mut self) {
        self.items.clear();
        self.total_bytes = 0;
    }
}

/// In-process QuickJS bridge implementing both `ScriptExecutor` and `CustomFieldScriptRunner`
/// without any external HTTP loopback hop.
#[derive(Debug, Clone)]
pub struct SandboxScriptBridge {
    sandbox: Arc<ScriptSandbox>,
}

impl SandboxScriptBridge {
    /// Wrap an in-process QuickJS [`ScriptSandbox`].
    #[must_use]
    pub fn new(sandbox: Arc<ScriptSandbox>) -> Self {
        Self { sandbox }
    }

    /// Borrow the underlying [`ScriptSandbox`].
    #[must_use]
    pub fn sandbox(&self) -> &ScriptSandbox {
        &self.sandbox
    }
}

impl ScriptExecutor for SandboxScriptBridge {
    fn execute(&self, request: ScriptExecutionRequest) -> Result<ScriptExecutionResult, CoreError> {
        let context = json!({ "flowId": request.flow_id });
        let req_payload = match request.hook.as_str() {
            "onRequest" => {
                let stage_req = if request.stage_value.is_null() {
                    request.request
                } else {
                    request.stage_value
                };
                SandboxScriptRequest::on_request(request.source, request.url, context, stage_req)
            }
            "onResponse" => {
                let stage_resp = if request.stage_value.is_null() {
                    request.response.unwrap_or(Value::Null)
                } else {
                    request.stage_value
                };
                SandboxScriptRequest::on_response(
                    request.source,
                    request.url,
                    context,
                    request.request,
                    stage_resp,
                )
            }
            "onEvent" => SandboxScriptRequest {
                source: request.source,
                hook: ScriptHook::OnEvent,
                context,
                url: request.url,
                request: request.request,
                response: request.response,
                event: Some(request.stage_value),
            },
            other => {
                return Err(CoreError::Validation(format!(
                    "Unsupported script hook '{other}'"
                )));
            }
        };

        let result = self
            .sandbox
            .execute(req_payload)
            .map_err(|err| CoreError::Validation(format!("JavaScript hook failed: {err}")))?;

        Ok(ScriptExecutionResult {
            value: result.value,
            logs: result.logs.into_iter().map(Value::String).collect(),
        })
    }
}

impl CustomFieldScriptRunner for SandboxScriptBridge {
    fn evaluate_custom_field(
        &self,
        request: CustomFieldScriptRequest,
    ) -> Result<Vec<Value>, CoreError> {
        let sandbox_req = SandboxFieldRequest {
            source: request.source,
            values: request.values,
            context: CustomFieldContext {
                name: request.name,
                url: Some(request.url),
                method: Some(request.method),
            },
        };
        let res = self
            .sandbox
            .execute_custom_field(sandbox_req)
            .map_err(|err| CoreError::Validation(err.to_string()))?;
        Ok(res.values)
    }
}

struct GateWaiter {
    record_id: String,
    original: Value,
    tx: oneshot::Sender<Result<Value, String>>,
}

/// Coordinates async breakpoint gates, pause/pass-through epoch signalling, and QuickJS execution.
pub struct GateManager {
    state: SharedProxyState,
    published: Arc<PublishedConfig>,
    waiters: Mutex<HashMap<String, GateWaiter>>,
    waiter_count: AtomicUsize,
    pause_tx: watch::Sender<(bool, u64)>,
    pause_rx: watch::Receiver<(bool, u64)>,
    events_tx: broadcast::Sender<ProxyEvent>,
    script_bridge: Arc<SandboxScriptBridge>,
    mcp_approval_key: Mutex<Option<Vec<u8>>>,
}

impl fmt::Debug for GateManager {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("GateManager")
            .field(
                "pending_waiters",
                &self.waiter_count.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl GateManager {
    /// Construct a new breakpoint gate coordinator.
    #[must_use]
    pub fn new(
        state: SharedProxyState,
        events_tx: broadcast::Sender<ProxyEvent>,
        script_bridge: Arc<SandboxScriptBridge>,
        mcp_approval_key: Option<Vec<u8>>,
    ) -> Self {
        let (paused, epoch, published) = {
            let guard = state.lock();
            (
                guard.settings.capture_paused,
                guard.capture_epoch,
                guard.published(),
            )
        };
        let (pause_tx, pause_rx) = watch::channel((paused, epoch));
        Self {
            state,
            published,
            waiters: Mutex::new(HashMap::new()),
            waiter_count: AtomicUsize::new(0),
            pause_tx,
            pause_rx,
            events_tx,
            script_bridge,
            mcp_approval_key: Mutex::new(mcp_approval_key),
        }
    }

    /// Return `true` if any breakpoint gate currently has an active waiter (lock-free).
    #[must_use]
    pub fn has_any_waiters(&self) -> bool {
        self.waiter_count.load(Ordering::Acquire) != 0
    }

    fn insert_waiter(&self, token: String, waiter: GateWaiter) {
        let mut waiters = self.waiters.lock();
        waiters.insert(token, waiter);
        self.waiter_count.store(waiters.len(), Ordering::Release);
    }

    fn remove_waiter(&self, token: &str) -> Option<GateWaiter> {
        let mut waiters = self.waiters.lock();
        let removed = waiters.remove(token);
        if removed.is_some() {
            self.waiter_count.store(waiters.len(), Ordering::Release);
        }
        removed
    }

    fn drain_waiters(&self) -> Vec<(String, GateWaiter)> {
        let mut waiters = self.waiters.lock();
        if waiters.is_empty() {
            return Vec::new();
        }
        let drained: Vec<_> = waiters.drain().collect();
        self.waiter_count.store(0, Ordering::Release);
        drained
    }

    /// Borrow the shared [`SandboxScriptBridge`].
    #[must_use]
    pub fn script_bridge(&self) -> &Arc<SandboxScriptBridge> {
        &self.script_bridge
    }

    /// Update the HMAC secret key used to verify MCP approval stamps.
    pub fn set_mcp_approval_key(&self, key: Option<Vec<u8>>) {
        *self.mcp_approval_key.lock() = key;
    }

    /// Subscribe to capture-paused and capture-epoch state transitions.
    #[must_use]
    pub fn subscribe_pause(&self) -> watch::Receiver<(bool, u64)> {
        self.pause_rx.clone()
    }

    /// Return the current `(capture_paused, capture_epoch)` tuple.
    ///
    /// Reads the engine's published pause cell, so it never takes the engine lock and a pause or
    /// resume applied by [`EngineState::update_settings`] is visible to the very next call.
    #[must_use]
    pub fn current_pause_and_epoch(&self) -> (bool, u64) {
        self.published.pause_and_epoch()
    }

    /// Lock-free handle to the published pause switch and rule/tool/scenario snapshots.
    #[must_use]
    pub fn published(&self) -> &Arc<PublishedConfig> {
        &self.published
    }

    /// Notify watchers of a pause/epoch transition and release all pending gates with their
    /// original values when `capturePaused` becomes `true`.
    pub fn sync_pause_state(&self) {
        let (paused, epoch) = {
            let mut guard = self.state.lock();
            let p = guard.settings.capture_paused;
            let e = guard.capture_epoch;
            if p {
                guard.release_all_gates_on_pause();
            }
            (p, e)
        };
        let _ = self.pause_tx.send((paused, epoch));
        if paused {
            let drained = self.drain_waiters();
            for (token, waiter) in drained {
                let record_id = waiter.record_id.clone();
                let _ = waiter.tx.send(Ok(waiter.original));
                let _ = self
                    .events_tx
                    .send(ProxyEvent::GateResolved { token, record_id });
            }
            let rev = self.state.lock().revision;
            let _ = self
                .events_tx
                .send(ProxyEvent::StateChanged { revision: rev });
        }
    }

    /// Check if `record_id` currently has an open pending breakpoint gate.
    #[must_use]
    pub fn has_pending_gate_for_record(&self, record_id: &str) -> bool {
        if !self.has_any_waiters() {
            return false;
        }
        self.waiters
            .lock()
            .values()
            .any(|w| w.record_id == record_id)
    }

    /// Return the set of record IDs currently paused at a breakpoint gate.
    #[must_use]
    pub fn pending_record_ids(&self) -> Vec<String> {
        if !self.has_any_waiters() {
            return Vec::new();
        }
        self.waiters
            .lock()
            .values()
            .map(|w| w.record_id.clone())
            .collect()
    }

    /// Cancel and reject all pending gates belonging to `record_id`.
    pub fn cancel_record(&self, record_id: &str, reason: &str) {
        if !self.has_any_waiters() {
            return;
        }
        let tokens: Vec<String> = {
            let waiters = self.waiters.lock();
            waiters
                .iter()
                .filter(|(_, w)| w.record_id == record_id)
                .map(|(t, _)| t.clone())
                .collect()
        };
        for token in tokens {
            let waiter = self.remove_waiter(&token);
            let _ = self.state.lock().resolve_pending_gate(&token);
            if let Some(w) = waiter {
                let _ = w.tx.send(Err(reason.to_string()));
            }
            let _ = self.events_tx.send(ProxyEvent::GateResolved {
                token,
                record_id: record_id.to_string(),
            });
        }
    }

    /// Cancel every pending gate (used when shutting down the proxy).
    pub fn cancel_all(&self, reason: &str) {
        if !self.has_any_waiters() {
            return;
        }
        let drained = self.drain_waiters();
        for (token, waiter) in drained {
            let record_id = waiter.record_id.clone();
            let _ = self.state.lock().resolve_pending_gate(&token);
            let _ = waiter.tx.send(Err(reason.to_string()));
            let _ = self
                .events_tx
                .send(ProxyEvent::GateResolved { token, record_id });
        }
    }

    /// Create a per-flow synchronous [`FlowGateHandler`] bound to `pauses`.
    #[must_use]
    pub fn flow_gate_handler(
        self: &Arc<Self>,
        pauses: Arc<Mutex<PauseAccumulator>>,
    ) -> FlowGateHandler {
        FlowGateHandler {
            manager: Arc::clone(self),
            pauses,
        }
    }

    /// Compute the MCP HMAC approval stamp preview (`POST /api/pending/{token}/approval`)
    /// for a proposed gate edit without resolving the gate.
    pub fn compute_approval_preview(
        &self,
        token: &str,
        candidate_value: Option<Value>,
    ) -> Result<Option<HmacApprovalStamp>, CoreError> {
        self.compute_approval_preview_with_decoded(token, candidate_value, None)
    }

    /// Preview approval for the same encoded message that a decoded edit will submit.
    pub fn compute_approval_preview_with_decoded(
        &self,
        token: &str,
        candidate_value: Option<Value>,
        decoded: Option<DecodedGateEdit>,
    ) -> Result<Option<HmacApprovalStamp>, CoreError> {
        let (gate, original, request_context, codecs, codec_keys) = {
            let guard = self.state.lock();
            let entry = guard
                .get_pending_gate(token)
                .ok_or_else(|| CoreError::Conflict {
                    code: "stale_gate".to_string(),
                    message: "Breakpoint is no longer pending".to_string(),
                })?;
            (
                entry.gate.clone(),
                entry.original.clone(),
                guard
                    .records
                    .get(&entry.gate.record_id)
                    .and_then(|r| r.request.clone()),
                guard.codecs.clone(),
                guard.codec_keys.clone(),
            )
        };
        let mut val = candidate_value.unwrap_or_else(|| gate.value.clone());
        if !val.is_object() {
            return Err(CoreError::Validation(
                "Edited message must be an object".to_string(),
            ));
        }
        if let Some(decoded_edit) = decoded {
            let original_msg: HttpMessage = serde_json::from_value(original.clone())
                .map_err(|_| CoreError::Validation("Invalid original message".into()))?;
            let candidate_msg: HttpMessage = serde_json::from_value(val.clone())
                .map_err(|_| CoreError::Validation("Invalid edited message".into()))?;
            let encoded = codecs::prepare_decoded_gate_edit(
                &codecs,
                &codec_keys,
                Some(self.script_bridge.as_ref()),
                &gate.stage,
                gate.url.as_deref().unwrap_or(""),
                &original_msg,
                &decoded_edit,
                &candidate_msg,
                request_context.as_ref(),
            )?;
            val = serde_json::to_value(encoded)?;
        }
        if self.state.lock().get_pending_gate(token).is_none() {
            return Err(CoreError::Conflict {
                code: "stale_gate".to_string(),
                message: "Breakpoint is no longer pending".to_string(),
            });
        }
        dry_run_gate_edit(&gate, &original, &val)?;
        gate_approval_for_edit(&gate, &original, &val)
    }

    /// Resolve a pending breakpoint gate from the API, MCP, or UI (`POST /api/pending/{token}`).
    pub fn resolve_gate(&self, token: &str, resolution: GateResolution) -> Result<(), CoreError> {
        match resolution {
            GateResolution::Drop => {
                let removed = self.state.lock().resolve_pending_gate(token)?;
                if let Some(waiter) = self.remove_waiter(token) {
                    let _ = waiter.tx.send(Err("Dropped by user".to_string()));
                }
                let _ = self.events_tx.send(ProxyEvent::GateResolved {
                    token: token.to_string(),
                    record_id: removed.gate.record_id,
                });
                let rev = self.state.lock().revision;
                let _ = self
                    .events_tx
                    .send(ProxyEvent::StateChanged { revision: rev });
                Ok(())
            }
            GateResolution::Continue {
                value,
                decoded,
                mcp,
                approval,
            } => {
                let (gate_snapshot, original_snapshot, request_context, codecs, codec_keys) = {
                    let guard = self.state.lock();
                    let entry =
                        guard
                            .get_pending_gate(token)
                            .ok_or_else(|| CoreError::Conflict {
                                code: "stale_gate".to_string(),
                                message: "Breakpoint is no longer pending".to_string(),
                            })?;
                    let req_ctx = guard
                        .records
                        .get(&entry.gate.record_id)
                        .and_then(|r| r.request.clone());
                    (
                        entry.gate.clone(),
                        entry.original.clone(),
                        req_ctx,
                        guard.codecs.clone(),
                        guard.codec_keys.clone(),
                    )
                };

                let mut candidate = value.unwrap_or_else(|| gate_snapshot.value.clone());
                if !candidate.is_object() {
                    return Err(CoreError::Validation(
                        "Edited message must be an object".to_string(),
                    ));
                }

                if let Some(decoded_edit) = decoded {
                    let original_msg: HttpMessage =
                        serde_json::from_value(original_snapshot.clone()).map_err(|_| {
                            CoreError::Validation("Invalid original message".into())
                        })?;
                    let candidate_msg: HttpMessage = serde_json::from_value(candidate.clone())
                        .map_err(|_| CoreError::Validation("Invalid edited message".into()))?;
                    let encoded = codecs::prepare_decoded_gate_edit(
                        &codecs,
                        &codec_keys,
                        Some(self.script_bridge.as_ref()),
                        &gate_snapshot.stage,
                        gate_snapshot.url.as_deref().unwrap_or(""),
                        &original_msg,
                        &decoded_edit,
                        &candidate_msg,
                        request_context.as_ref(),
                    )?;
                    candidate = serde_json::to_value(encoded)?;
                }

                dry_run_gate_edit(&gate_snapshot, &original_snapshot, &candidate)?;

                if mcp {
                    if !self.waiters.lock().contains_key(token) {
                        return Err(CoreError::Conflict {
                            code: "stale_gate".to_string(),
                            message: "Breakpoint connection is no longer active".to_string(),
                        });
                    }
                    if let Some(stamp) =
                        gate_approval_for_edit(&gate_snapshot, &original_snapshot, &candidate)?
                    {
                        let key = self.mcp_approval_key.lock();
                        let key_bytes = key.as_deref().unwrap_or(&[]);
                        if !security::verify_approval_stamp(
                            key_bytes,
                            &stamp.stamp,
                            approval.as_deref(),
                        ) {
                            return Err(CoreError::Forbidden {
                                code: "approval_required".to_string(),
                                message: "Edit requires explicit user approval".to_string(),
                            });
                        }
                    }
                }

                let removed = self.state.lock().resolve_pending_gate(token)?;
                if let Some(waiter) = self.remove_waiter(token) {
                    let _ = waiter.tx.send(Ok(candidate));
                }
                let _ = self.events_tx.send(ProxyEvent::GateResolved {
                    token: token.to_string(),
                    record_id: removed.gate.record_id,
                });
                let rev = self.state.lock().revision;
                let _ = self
                    .events_tx
                    .send(ProxyEvent::StateChanged { revision: rev });
                Ok(())
            }
        }
    }
}

/// Per-flow [`RuleGateHandler`] bridge registering gates in `GateManager` + `EngineState`.
pub struct FlowGateHandler {
    manager: Arc<GateManager>,
    pauses: Arc<Mutex<PauseAccumulator>>,
}

impl RuleGateHandler for FlowGateHandler {
    fn pause_at_gate(
        &self,
        ctx: &FlowRuleContext,
        stage: &str,
        url: &str,
        method: &str,
        matched_rules: &[String],
        value: Value,
        original: Value,
    ) -> Result<Value, CoreError> {
        let (paused, start_epoch) = self.manager.current_pause_and_epoch();
        if ctx.bypass_rules(paused) {
            return Ok(original);
        }

        let token = Uuid::new_v4().to_string();
        let paused_at_s = storage::now_epoch_secs();
        let paused_at_ms = (paused_at_s * 1000.0) as i64;
        let gate = PendingGate {
            token: token.clone(),
            record_id: ctx.flow_id.clone(),
            stage: stage.to_string(),
            value,
            url: Some(url.to_string()),
            method: Some(method.to_string()),
            matched_rules: matched_rules.to_vec(),
            paused_at: Some(paused_at_ms),
        };

        let (tx, rx) = oneshot::channel::<Result<Value, String>>();
        self.manager.insert_waiter(
            token.clone(),
            GateWaiter {
                record_id: ctx.flow_id.clone(),
                original: original.clone(),
                tx,
            },
        );

        let rev = {
            let mut st = self.manager.state.lock();
            if st.settings.capture_paused || st.capture_epoch != start_epoch {
                drop(st);
                self.manager.remove_waiter(&token);
                return Ok(original);
            }
            st.insert_pending_gate(gate.clone(), original.clone());
            st.revision
        };
        let _ = self.manager.events_tx.send(ProxyEvent::GateOpened { gate });
        let _ = self
            .manager
            .events_tx
            .send(ProxyEvent::StateChanged { revision: rev });

        let recv_result = rx.blocking_recv();
        let ended_s = storage::now_epoch_secs();
        self.pauses.lock().note_pause(stage, paused_at_s, ended_s);
        self.manager.remove_waiter(&token);
        let _ = self.manager.state.lock().resolve_pending_gate(&token);

        match recv_result {
            Ok(Ok(edited)) => {
                let (paused_after, epoch_after) = self.manager.current_pause_and_epoch();
                if ctx.bypass_rules(paused_after) || epoch_after != start_epoch {
                    Ok(original)
                } else {
                    Ok(edited)
                }
            }
            Ok(Err(reason)) => Err(CoreError::Validation(reason)),
            Err(_) => Err(CoreError::Validation(
                "Breakpoint connection closed".to_string(),
            )),
        }
    }
}

/// Validate a proposed gate edit before releasing the gate (`service.py` / `api.py:355-390`).
pub fn dry_run_gate_edit(
    gate: &PendingGate,
    original: &Value,
    candidate: &Value,
) -> Result<(), CoreError> {
    if !candidate.is_object() {
        return Err(CoreError::Validation(
            "Edited message must be an object".to_string(),
        ));
    }
    match gate.stage.as_str() {
        "request" => {
            let orig_msg: HttpMessage = serde_json::from_value(original.clone())
                .map_err(|_| CoreError::Validation("Invalid original request".into()))?;
            let raw = decode_message_bytes(&orig_msg);
            let mut req = RuleRequest {
                url: orig_msg
                    .url
                    .clone()
                    .or_else(|| gate.url.clone())
                    .unwrap_or_default(),
                method: orig_msg
                    .method
                    .clone()
                    .or_else(|| gate.method.clone())
                    .unwrap_or_else(|| "GET".to_string()),
                headers: orig_msg.headers.clone(),
                body: raw,
                is_streamed: orig_msg.body_unavailable.unwrap_or(false),
                body_unavailable: orig_msg.body_unavailable.unwrap_or(false),
            };
            rules::apply_message_to_request(&mut req, candidate)?;
        }
        "response" => {
            let orig_msg: HttpMessage = serde_json::from_value(original.clone())
                .map_err(|_| CoreError::Validation("Invalid original response".into()))?;
            let is_streamed = orig_msg.body_unavailable.unwrap_or(false);
            let headers_only = is_streamed
                || gate
                    .method
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("HEAD"));
            let mut resp = RuleResponse {
                status_code: orig_msg.status_code.unwrap_or(200),
                headers: orig_msg.headers.clone(),
                body: if is_streamed {
                    None
                } else {
                    Some(decode_message_bytes(&orig_msg))
                },
                is_streamed,
            };
            if is_streamed {
                let candidate_msg: HttpMessage = serde_json::from_value(candidate.clone())
                    .map_err(|_| CoreError::Validation("Invalid edited response".into()))?;
                let has_body_edit =
                    !candidate_msg.body.is_empty() || !candidate_msg.body_base64.is_empty();
                let edited_status = candidate_msg.status_code.unwrap_or(resp.status_code);
                streamglass_core::validate_streamed_header_edit(
                    &orig_msg.headers,
                    &candidate_msg.headers,
                    edited_status,
                    has_body_edit,
                )?;
            }
            rules::apply_message_to_response(&mut resp, candidate, headers_only)?;
        }
        "event" => {
            let ev: SseEvent = serde_json::from_value(candidate.clone())
                .map_err(|e| CoreError::Validation(format!("Invalid SSE event: {e}")))?;
            sse::serialize_sse_event(&ev)?;
        }
        other => {
            return Err(CoreError::Validation(format!(
                "Unsupported gate stage '{other}'"
            )));
        }
    }
    Ok(())
}

/// Compute `HmacApprovalStamp` for an edited gate value (`api.py:413-438`).
pub fn gate_approval_for_edit(
    gate: &PendingGate,
    original: &Value,
    candidate: &Value,
) -> Result<Option<HmacApprovalStamp>, CoreError> {
    match gate.stage.as_str() {
        "event" => {
            let orig_ev: SseEvent = serde_json::from_value(original.clone())
                .map_err(|e| CoreError::Validation(format!("Invalid original SSE event: {e}")))?;
            let edit_ev: SseEvent = serde_json::from_value(candidate.clone())
                .map_err(|e| CoreError::Validation(format!("Invalid SSE event: {e}")))?;
            let orig_raw = sse::serialize_sse_event(&orig_ev)?;
            let edit_raw = sse::serialize_sse_event(&edit_ev)?;
            security::event_gate_approval(&gate.token, candidate, &orig_raw, &edit_raw)
        }
        "request" => {
            let orig_url = original
                .get("url")
                .and_then(Value::as_str)
                .or(gate.url.as_deref())
                .unwrap_or("");
            let edit_url = candidate
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or(orig_url);
            let Some(orig_parts) = rules::parse_url_parts(orig_url) else {
                return Ok(None);
            };
            let Some(edit_parts) = rules::parse_url_parts(edit_url) else {
                return Ok(None);
            };
            security::redirect_gate_approval(
                &gate.token,
                candidate,
                (&orig_parts.scheme, &orig_parts.host, orig_parts.port),
                (&edit_parts.scheme, &edit_parts.host, edit_parts.port),
            )
        }
        "response" => {
            let orig_msg: HttpMessage = serde_json::from_value(original.clone())
                .map_err(|_| CoreError::Validation("Invalid original response".into()))?;
            let mut resp = RuleResponse {
                status_code: orig_msg.status_code.unwrap_or(200),
                headers: orig_msg.headers.clone(),
                body: if orig_msg.body_unavailable.unwrap_or(false) {
                    None
                } else {
                    Some(decode_message_bytes(&orig_msg))
                },
                is_streamed: orig_msg.body_unavailable.unwrap_or(false),
            };
            let orig_raw = resp.body.clone();
            let headers_only = resp.is_streamed
                || gate
                    .method
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("HEAD"));
            rules::apply_message_to_response(&mut resp, candidate, headers_only)?;
            security::response_gate_approval(
                &gate.token,
                candidate,
                orig_msg.status_code.unwrap_or(200),
                &orig_msg.headers,
                orig_raw.as_deref(),
                resp.status_code,
                &resp.headers,
                resp.body.as_deref(),
            )
        }
        _ => Ok(None),
    }
}

fn decode_message_bytes(msg: &HttpMessage) -> Vec<u8> {
    use base64::Engine as _;

    if !msg.body_base64.is_empty()
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&msg.body_base64)
    {
        return bytes;
    }
    msg.body.as_bytes().to_vec()
}
