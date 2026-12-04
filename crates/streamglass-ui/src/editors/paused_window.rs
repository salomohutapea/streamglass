//! Live Breakpoints window (`F/PausedWindow.tsx`, spec §3.C).
//!
//! [`PausedModel`] is the GPUI-free state machine, unit tested against
//! [`crate::bridge::MockBridge`]: the oldest-first gate list, per-token [`GateDraft`]s, gates
//! whose connection ended while paused (kept in place, read-only, until dismissed), selection
//! that moves to the next oldest gate when the current one goes away, gate resolution through
//! `UiBackendBridge::resolve_gate`, and the close guard.
//!
//! [`PausedWindow`] is the view: a 260px rail of paused gates and the stage-aware editor
//! (request URL/method/headers/body; response status/headers/body with an optional decoded
//! body; SSE event type/id/retry/data with the read-only request context and prior events),
//! footer **Drop connection** / **Continue ⌘↵**, or **Dismiss** for a disconnected gate.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, ClickEvent, ClipboardItem, Context, DragMoveEvent, Entity,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, relative,
};
use serde_json::Value;
use streamglass_core::{
    CaptureRecord, DecodedGateEdit, GateResolution, HttpMessage, PendingGate, SseEvent, StateRow,
};

use super::json_body::{
    body_text, editable_body, format_header_pairs, header_pairs_value, parse_header_pairs,
    prepare_json, resolved_body,
};
use super::widgets::{
    banner, bordered_input, empty_state, field, footer, mono_font, section_heading, stage_badge,
    window_header,
};
use crate::actions::{self, contexts};
use crate::bridge::{BridgeResult, SharedBridge, UiBackendBridge};
use crate::components::editor_support;
use crate::components::splitter::clamp_size;
use crate::components::{
    Splitter, SplitterAxis, SplitterState, close_current_window, motion, window_drag_root,
};
use crate::inspector::json_format::{FOLDING_LIMIT_BYTES, language_for};
use crate::state::AppStore;
use crate::theme::{
    ActiveStreamglassTheme, BannerTone, StreamglassPalette, metrics, radii, typography,
};

/// Invisible settle before auto-closing, so a follow-up response/event gate stays in this window.
pub const CLOSE_SETTLE: Duration = Duration::from_millis(350);
const LIST_WIDTH: f32 = 260.0;
/// Request context pane: starts at 45% of the editor area, so request and response split
/// about 45:55 and the editable response pane stays the larger one.
const REQUEST_PANE_DEFAULT_FRACTION: f32 = 0.45;
const REQUEST_PANE_MIN: f32 = 220.0;
const REQUEST_PANE_MAX_FRACTION: f32 = 0.55;

/// Initial request pane width for a window `viewport_width` wide, within the drag limits.
pub fn request_pane_default(viewport_width: f32) -> f32 {
    ((viewport_width - LIST_WIDTH) * REQUEST_PANE_DEFAULT_FRACTION)
        .clamp(REQUEST_PANE_MIN, request_pane_max(viewport_width))
}

/// Widest the request pane may grow: 55% of the editor area (the window minus the rail).
pub fn request_pane_max(viewport_width: f32) -> f32 {
    ((viewport_width - LIST_WIDTH) * REQUEST_PANE_MAX_FRACTION).max(REQUEST_PANE_MIN)
}

/// Drag payload of the request-pane splitter.
#[derive(Clone, Copy)]
struct RequestSplitDrag;
const STACK_WIDTH: f32 = 820.0;
const STATUS_ERROR: &str = "Use a status code from 200 to 599.";
const RETRY_ERROR: &str = "Retry must be a whole number of milliseconds.";

// ===========================================================================
// Pure helpers
// ===========================================================================

/// `formatWait`: `42s`, `3m 05s`, `1h 02m`.
pub fn format_wait(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    if seconds < 60 {
        return format!("{seconds}s");
    }
    let minutes = seconds / 60;
    if minutes < 60 {
        return format!("{minutes}m {:02}s", seconds % 60);
    }
    format!("{}h {:02}m", minutes / 60, minutes % 60)
}

/// `splitUrl`: host and path+query, or the whole text as the path when it is not a URL.
pub fn split_url(url: &str) -> (String, String) {
    match crate::state::parse_url(url) {
        Some(parsed) if !parsed.host.is_empty() => {
            (parsed.host, format!("{}{}", parsed.pathname, parsed.search))
        }
        _ => (String::new(), url.to_string()),
    }
}

/// `isDisconnect`.
pub fn is_disconnect(reason: &str) -> bool {
    reason.to_ascii_lowercase().contains("disconnect")
}

/// `endedConsequence`: what can no longer happen once the connection is gone.
pub fn ended_consequence(stage: &str) -> &'static str {
    match stage {
        "event" => "The device can no longer receive this event.",
        "response" => "The device can no longer receive this response.",
        _ => "This request can no longer be sent, and the device will not get a response.",
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn value_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn gate_url(gate: &PendingGate) -> String {
    gate.url
        .clone()
        .or_else(|| value_str(&gate.value, "url").map(str::to_string))
        .unwrap_or_default()
}

fn gate_method(gate: &PendingGate) -> String {
    gate.method
        .clone()
        .or_else(|| value_str(&gate.value, "method").map(str::to_string))
        .unwrap_or_else(|| "HTTP".into())
}

fn body_unavailable(gate: &PendingGate) -> bool {
    gate.value
        .get("bodyUnavailable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn header_count(gate: &PendingGate) -> usize {
    gate.value
        .get("headers")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

// ===========================================================================
// Drafts
// ===========================================================================

/// Which body the response editor shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BodyMode {
    #[default]
    Raw,
    Decoded,
}

/// A codec-decoded response body (`POST /api/pending/{token}/decode`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedBody {
    pub codec_id: String,
    pub body: String,
    pub warning: String,
    pub editable: bool,
}

/// Decodes a response gate's body by token. [`PausedWindow::new`] installs a default decoder
/// backed by [`UiBackendBridge::decode_pending_gate`] via [`bridge_gate_decoder`]; callers can
/// override or disable it with [`PausedWindow::set_decoder`].
pub type GateDecoder = Arc<dyn Fn(&str) -> Result<DecodedBody, String> + Send + Sync>;

/// Build a [`GateDecoder`] backed by [`UiBackendBridge::decode_pending_gate`].
pub fn bridge_gate_decoder(bridge: SharedBridge) -> GateDecoder {
    Arc::new(move |token: &str| {
        let raw = bridge
            .decode_pending_gate(token, None)
            .map_err(|e| e.to_string())?;
        let decoded = crate::bridge::parse_codec_decode(raw)?;
        Ok(DecodedBody {
            codec_id: decoded.codec_id,
            body: decoded.body,
            warning: decoded.warning,
            editable: decoded.editable,
        })
    })
}

/// The editable copy of a paused message, kept per gate token across selection changes and
/// after the gate's connection ends (read-only) until dismissed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GateDraft {
    pub url: String,
    pub method: String,
    pub headers: String,
    pub body: String,
    pub status: String,
    pub event: String,
    pub event_id: String,
    pub retry: String,
    pub decoded: Option<DecodedBody>,
    pub decoded_text: String,
    pub body_mode: BodyMode,
}

impl GateDraft {
    /// `draftFor`: the gate's current value as editable text.
    pub fn for_gate(gate: &PendingGate) -> Self {
        let value = &gate.value;
        let event_stage = gate.stage == "event";
        Self {
            url: value_str(value, "url")
                .map(str::to_string)
                .or_else(|| gate.url.clone())
                .unwrap_or_default(),
            method: value_str(value, "method")
                .map(str::to_string)
                .or_else(|| gate.method.clone())
                .unwrap_or_default(),
            headers: format_header_pairs(value.get("headers")),
            body: editable_body(value.get(if event_stage { "data" } else { "body" })),
            status: value
                .get("statusCode")
                .and_then(Value::as_u64)
                .unwrap_or(200)
                .to_string(),
            event: value_str(value, "event").unwrap_or("message").to_string(),
            event_id: body_text(value.get("id")),
            retry: body_text(value.get("retry")),
            decoded: None,
            decoded_text: String::new(),
            body_mode: BodyMode::Raw,
        }
    }

    /// Whether anything differs from the gate's value (including an edited decoded body).
    pub fn is_dirty(&self, gate: &PendingGate) -> bool {
        let fresh = Self::for_gate(gate);
        let fields = |d: &Self| {
            (
                d.url.clone(),
                d.method.clone(),
                d.headers.clone(),
                d.body.clone(),
                d.status.clone(),
                d.event.clone(),
                d.event_id.clone(),
                d.retry.clone(),
            )
        };
        fields(self) != fields(&fresh)
            || self
                .decoded
                .as_ref()
                .is_some_and(|decoded| decoded.body != self.decoded_text)
    }

    /// The decoded edit to send, when the decoded body was changed.
    pub fn decoded_edit(&self) -> Option<DecodedGateEdit> {
        self.decoded
            .as_ref()
            .filter(|decoded| decoded.body != self.decoded_text)
            .map(|decoded| DecodedGateEdit {
                codec_id: decoded.codec_id.clone(),
                body: self.decoded_text.clone(),
            })
    }

    /// The `Continue` payload, validated like the original (headers, status, retry).
    pub fn continue_resolution(&self, gate: &PendingGate) -> Result<GateResolution, String> {
        let mut value = gate.value.clone();
        if !value.is_object() {
            value = Value::Object(Default::default());
        }
        let object = value.as_object_mut().expect("object");
        if gate.stage == "event" {
            object.insert("event".into(), Value::String(self.event.clone()));
            object.insert(
                "data".into(),
                resolved_body(&self.body, gate.value.get("data")),
            );
            if self.event_id != body_text(gate.value.get("id")) {
                if self.event_id.is_empty() {
                    object.remove("id");
                } else {
                    object.insert("id".into(), Value::String(self.event_id.clone()));
                }
            }
            if self.retry != body_text(gate.value.get("retry")) {
                let retry = self.retry.trim();
                if retry.is_empty() {
                    object.remove("retry");
                } else {
                    let millis: u64 = retry.parse().map_err(|_| RETRY_ERROR.to_string())?;
                    object.insert("retry".into(), Value::from(millis));
                }
            }
        } else {
            let headers = parse_header_pairs(&self.headers)?;
            object.insert("headers".into(), header_pairs_value(&headers));
            if self.body != editable_body(gate.value.get("body")) {
                object.insert("body".into(), Value::String(self.body.clone()));
            }
            if gate.stage == "request" {
                object.insert("url".into(), Value::String(self.url.clone()));
                object.insert("method".into(), Value::String(self.method.clone()));
            } else {
                let status: i64 = self
                    .status
                    .trim()
                    .parse()
                    .map_err(|_| STATUS_ERROR.to_string())?;
                let switching = status == 101
                    && gate.value.get("statusCode").and_then(Value::as_i64) == Some(101);
                if !(200..=599).contains(&status) && !switching {
                    return Err(STATUS_ERROR.into());
                }
                object.insert("statusCode".into(), Value::from(status));
            }
        }
        Ok(GateResolution::Continue {
            value: Some(value),
            decoded: self.decoded_edit(),
            mcp: false,
            approval: None,
        })
    }
}

// ===========================================================================
// Ended gates & context
// ===========================================================================

/// A gate whose connection closed while paused (`EndedGate`).
#[derive(Debug, Clone, PartialEq)]
pub struct EndedGate {
    pub gate: PendingGate,
    pub reason: String,
    pub paused_ms: i64,
}

/// `endedGates`: seen gates that vanished without being resolved here and whose flow errored.
pub fn ended_gates<R: Borrow<StateRow>>(
    seen: &HashMap<String, PendingGate>,
    live: &HashSet<&str>,
    resolved: &HashSet<String>,
    records: &[R],
    now: i64,
) -> Vec<EndedGate> {
    let mut ended: Vec<EndedGate> = seen
        .values()
        .filter(|gate| !live.contains(gate.token.as_str()) && !resolved.contains(&gate.token))
        .filter_map(|gate| {
            let record = records
                .iter()
                .map(Borrow::borrow)
                .find(|row| row.id == gate.record_id)?;
            (record.state == "error").then(|| EndedGate {
                gate: gate.clone(),
                reason: record
                    .error
                    .clone()
                    .filter(|e| !e.is_empty())
                    .unwrap_or_else(|| "The connection closed".into()),
                paused_ms: now - gate.paused_at.unwrap_or(now),
            })
        })
        .collect();
    ended.sort_by_key(|item| item.gate.paused_at.unwrap_or(0));
    ended
}

/// One rail entry: a live gate or a disconnected one.
#[derive(Debug, Clone, Copy)]
pub struct GateEntry<'a> {
    pub gate: &'a PendingGate,
    pub ended: Option<&'a EndedGate>,
}

/// Read-only request context and earlier SSE events for response/event gates.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GateContext {
    pub request: Option<HttpMessage>,
    pub events: Vec<SseEvent>,
    pub event_count: u64,
    pub capture_warning: Option<String>,
}

impl GateContext {
    /// Events before the paused one (`sequence < gate.value.sequence`).
    pub fn from_record(record: &CaptureRecord, gate: &PendingGate) -> Self {
        let sequence = gate.value.get("sequence").and_then(Value::as_u64);
        Self {
            request: record.request.clone(),
            events: record
                .events
                .iter()
                .filter(|event| sequence.is_none_or(|limit| event.sequence < limit))
                .cloned()
                .collect(),
            event_count: record.event_count,
            capture_warning: record.capture_warning.clone(),
        }
    }
}

// ===========================================================================
// Model
// ===========================================================================

/// Which way to resolve a gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateAction {
    Continue,
    Drop,
}

/// The Paused window's state machine.
#[derive(Debug, Default)]
pub struct PausedModel {
    pub loaded: bool,
    /// Live gates in server (creation) order.
    pub pending: Vec<PendingGate>,
    pub drafts: HashMap<String, GateDraft>,
    /// Resolved here; hidden until the engine drops them.
    pub resolved: HashSet<String>,
    /// Disconnected gates still shown.
    pub lost: Vec<EndedGate>,
    pub selected: Option<String>,
    pub contexts: HashMap<String, Result<GateContext, String>>,
    pub devices: HashMap<String, String>,
    pub notice: String,
    pub error: String,
    pub busy: bool,
    pub had_gates: bool,
    seen: HashMap<String, PendingGate>,
    previous_order: Vec<String>,
}

impl PausedModel {
    pub fn new(selected: Option<String>) -> Self {
        Self {
            selected,
            ..Self::default()
        }
    }

    /// Take a fresh engine snapshot: detect gates cut off while paused, prune drafts of gates
    /// that are neither live nor shown as disconnected, and keep a valid selection.
    pub fn apply_snapshot(&mut self, pending: &[PendingGate], records: &[StateRow], now: i64) {
        self.apply_snapshot_inner(pending, records, now);
    }

    /// [`Self::apply_snapshot`] for shared snapshot row slices.
    pub fn apply_shared_snapshot(
        &mut self,
        pending: &[PendingGate],
        records: &[std::sync::Arc<StateRow>],
        now: i64,
    ) {
        self.apply_snapshot_inner(pending, records, now);
    }

    fn apply_snapshot_inner<R: Borrow<StateRow>>(
        &mut self,
        pending: &[PendingGate],
        records: &[R],
        now: i64,
    ) {
        let live: HashSet<&str> = pending.iter().map(|gate| gate.token.as_str()).collect();
        let ended = ended_gates(&self.seen, &live, &self.resolved, records, now);
        self.lost.extend(ended);
        self.seen = pending
            .iter()
            .map(|gate| (gate.token.clone(), gate.clone()))
            .collect();
        self.resolved.retain(|token| live.contains(token.as_str()));
        let lost: HashSet<&str> = self
            .lost
            .iter()
            .map(|item| item.gate.token.as_str())
            .collect();
        self.drafts
            .retain(|token, _| live.contains(token.as_str()) || lost.contains(token.as_str()));
        self.contexts
            .retain(|token, _| live.contains(token.as_str()) || lost.contains(token.as_str()));
        self.devices = records
            .iter()
            .map(Borrow::borrow)
            .filter(|row| !row.device.is_empty())
            .map(|row| {
                (
                    row.id.clone(),
                    row.device_name
                        .clone()
                        .unwrap_or_else(|| row.device.clone()),
                )
            })
            .collect();
        self.pending = pending.to_vec();
        self.loaded = true;
        if !self.live_gates().is_empty() {
            self.had_gates = true;
        }
        self.reselect();
    }

    /// Live gates not resolved here, oldest pause first (server order breaks ties).
    pub fn live_gates(&self) -> Vec<&PendingGate> {
        let mut gates: Vec<&PendingGate> = self
            .pending
            .iter()
            .filter(|gate| !self.resolved.contains(&gate.token))
            .collect();
        gates.sort_by_key(|gate| gate.paused_at.unwrap_or(0));
        gates
    }

    /// `pausedEntries`: live and disconnected gates in one list, oldest pause first.
    pub fn entries(&self) -> Vec<GateEntry<'_>> {
        let mut entries: Vec<GateEntry<'_>> = self
            .live_gates()
            .into_iter()
            .map(|gate| GateEntry { gate, ended: None })
            .chain(self.lost.iter().map(|item| GateEntry {
                gate: &item.gate,
                ended: Some(item),
            }))
            .collect();
        entries.sort_by_key(|entry| entry.gate.paused_at.unwrap_or(0));
        entries
    }

    pub fn current(&self) -> Option<GateEntry<'_>> {
        let selected = self.selected.as_deref()?;
        self.entries()
            .into_iter()
            .find(|entry| entry.gate.token == selected)
    }

    fn entry(&self, token: &str) -> Option<GateEntry<'_>> {
        self.entries()
            .into_iter()
            .find(|entry| entry.gate.token == token)
    }

    pub fn select(&mut self, token: &str) {
        self.selected = Some(token.to_string());
        self.reselect();
    }

    /// When the selected gate is gone, move to the next oldest after it, else the first.
    fn reselect(&mut self) {
        let order: Vec<String> = self
            .entries()
            .iter()
            .map(|entry| entry.gate.token.clone())
            .collect();
        if self.loaded && self.current().is_none() {
            let position = self
                .selected
                .as_ref()
                .and_then(|token| self.previous_order.iter().position(|t| t == token));
            let next = position.and_then(|index| {
                self.previous_order[index + 1..]
                    .iter()
                    .find(|token| order.contains(token))
                    .cloned()
            });
            self.selected = next.or_else(|| order.first().cloned());
        }
        self.previous_order = order;
    }

    /// The draft for `token`, or a fresh one from the gate.
    pub fn draft(&self, token: &str) -> Option<GateDraft> {
        self.drafts.get(token).cloned().or_else(|| {
            self.entry(token)
                .map(|entry| GateDraft::for_gate(entry.gate))
        })
    }

    /// Edit the draft of a live gate. Disconnected drafts are read-only.
    pub fn update_draft(&mut self, token: &str, edit: impl FnOnce(&mut GateDraft)) -> bool {
        let Some(entry) = self.entry(token) else {
            return false;
        };
        if entry.ended.is_some() {
            return false;
        }
        let fresh = GateDraft::for_gate(entry.gate);
        edit(self.drafts.entry(token.to_string()).or_insert(fresh));
        true
    }

    /// `Reset Draft`: back to the gate's value (live gates only).
    pub fn reset_draft(&mut self, token: &str) -> bool {
        let live = self.entry(token).is_some_and(|entry| entry.ended.is_none());
        if live {
            self.drafts.remove(token);
        }
        live
    }

    /// `Dismiss Disconnected`: drop an ended gate and its draft.
    pub fn dismiss(&mut self, token: &str) {
        self.lost.retain(|item| item.gate.token != token);
        self.drafts.remove(token);
        self.contexts.remove(token);
        self.reselect();
    }

    /// Continue or drop the selected live gate through the bridge.
    pub fn resolve(
        &mut self,
        bridge: &dyn UiBackendBridge,
        action: GateAction,
    ) -> Result<(), String> {
        let Some((token, resolution)) = self.begin_resolution(action)? else {
            return Ok(());
        };
        let result = bridge.resolve_gate(token.clone(), resolution);
        self.finish_resolution(token, action, result)
    }

    fn begin_resolution(
        &mut self,
        action: GateAction,
    ) -> Result<Option<(String, GateResolution)>, String> {
        let Some(entry) = self.current() else {
            return Err("Nothing paused".into());
        };
        if self.busy || entry.ended.is_some() {
            return Ok(None);
        }
        let token = entry.gate.token.clone();
        let resolution = match action {
            GateAction::Drop => GateResolution::Drop,
            GateAction::Continue => {
                let draft = self
                    .drafts
                    .get(&token)
                    .cloned()
                    .unwrap_or_else(|| GateDraft::for_gate(entry.gate));
                match draft.continue_resolution(entry.gate) {
                    Ok(resolution) => resolution,
                    Err(message) => {
                        self.error = message.clone();
                        return Err(message);
                    }
                }
            }
        };
        self.busy = true;
        self.error.clear();
        Ok(Some((token, resolution)))
    }

    fn finish_resolution(
        &mut self,
        token: String,
        action: GateAction,
        result: BridgeResult<()>,
    ) -> Result<(), String> {
        self.busy = false;
        match result {
            Ok(()) => {
                self.lost.retain(|entry| entry.gate.token != token);
                self.resolved.insert(token);
                self.notice = if action == GateAction::Drop {
                    "Connection dropped."
                } else {
                    "Traffic continued."
                }
                .into();
                self.reselect();
                Ok(())
            }
            Err(error) => {
                self.error = error.to_string();
                Err(self.error.clone())
            }
        }
    }

    /// Header summary: `N paused · M disconnected`, or "Nothing paused".
    pub fn summary(&self) -> String {
        let live = self.live_gates().len();
        let mut parts = Vec::new();
        if live > 0 {
            parts.push(format!("{live} paused"));
        } else if self.lost.is_empty() {
            parts.push("Nothing paused".to_string());
        }
        if !self.lost.is_empty() {
            parts.push(format!("{} disconnected", self.lost.len()));
        }
        parts.join(" · ")
    }

    /// Close guard: no held traffic in the latest engine state (gates resolved here are
    /// excluded). Disconnected drafts were never sent and do not block closing.
    pub fn can_close_without_prompt(&self, pending: &[PendingGate]) -> bool {
        pending
            .iter()
            .all(|gate| self.resolved.contains(&gate.token))
    }

    /// The last held gate was handled here and nothing disconnected is shown; the view closes
    /// after [`CLOSE_SETTLE`] once a fresh read agrees.
    pub fn auto_close_candidate(&self) -> bool {
        self.loaded && self.had_gates && self.live_gates().is_empty() && self.lost.is_empty()
    }
}

// ===========================================================================
// View
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftField {
    Url,
    Method,
    Status,
    Event,
    EventId,
    Retry,
    Headers,
    Body,
    Decoded,
}

/// The live Breakpoints window.
pub struct PausedWindow {
    model: PausedModel,
    bridge: SharedBridge,
    store: Entity<AppStore>,
    decoder: Option<GateDecoder>,
    url: Entity<InputState>,
    method: Entity<InputState>,
    status: Entity<InputState>,
    event: Entity<InputState>,
    event_id: Entity<InputState>,
    retry: Entity<InputState>,
    headers: Entity<EditorState>,
    body: Entity<EditorState>,
    decoded: Entity<EditorState>,
    request_body: Entity<EditorState>,
    /// `(selected token, context loaded)` for [`Self::request_body`], so the 1 s ticker never resets scroll.
    request_body_key: Option<(String, bool)>,
    /// Token whose draft is currently loaded into the inputs.
    loaded_token: Option<String>,
    show_headers: bool,
    show_request_headers: bool,
    expanded_events: HashSet<usize>,
    request_split: SplitterState,
    request_split_focus: FocusHandle,
    edit_scroll: ScrollHandle,
    focus_handle: FocusHandle,
    _ticker: Task<()>,
    context_loading: HashSet<String>,
    _close: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for PausedWindow {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl PausedWindow {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let bridge = crate::bridge(cx);
        let mut model = PausedModel::new(None);
        {
            let snapshot = &store.read(cx).snapshot;
            model.apply_shared_snapshot(&snapshot.pending, &snapshot.records, now_ms());
        }
        let input =
            |window: &mut Window, cx: &mut Context<Self>| cx.new(|cx| InputState::new(window, cx));
        let (url, method, status, event, event_id) = (
            input(window, cx),
            input(window, cx),
            input(window, cx),
            input(window, cx),
            input(window, cx),
        );
        let retry = cx.new(|cx| InputState::new(window, cx).placeholder("Milliseconds"));
        let json_editor = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                EditorState::new(window, cx)
                    .language("json")
                    .line_number(true)
                    .folding(true)
                    .searchable(true)
                    .replaceable(true)
                    .scroll_bounce(false)
                    .scroll_beyond_last_line(Some(0))
                    .soft_wrap(true)
                    .context_menu(true)
            })
        };
        let (headers, body, decoded) = (
            json_editor(window, cx),
            json_editor(window, cx),
            json_editor(window, cx),
        );
        let request_body = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("plaintext")
                .placeholder("No request body")
                .line_number(true)
                .folding(true)
                .searchable(true)
                .scroll_bounce(false)
                .scroll_beyond_last_line(Some(0))
                .soft_wrap(true)
                .context_menu(true)
        });

        let mut subscriptions = vec![
            cx.observe_in(&store, window, |this, store, window, cx| {
                let (pending, records) = {
                    let snapshot = &store.read(cx).snapshot;
                    (snapshot.pending.clone(), snapshot.records.clone())
                };
                this.model
                    .apply_shared_snapshot(&pending, &records, now_ms());
                this.after_change(window, cx);
            }),
            editor_support::observe_editor_search(&headers, window, cx),
            editor_support::observe_editor_search(&body, window, cx),
            editor_support::observe_editor_search(&decoded, window, cx),
            editor_support::observe_editor_search(&request_body, window, cx),
        ];
        for (state, field) in [
            (&url, DraftField::Url),
            (&method, DraftField::Method),
            (&status, DraftField::Status),
            (&event, DraftField::Event),
            (&event_id, DraftField::EventId),
            (&retry, DraftField::Retry),
        ] {
            subscriptions.push(cx.subscribe_in(
                state,
                window,
                move |this, state, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        let value = state.read(cx).value().to_string();
                        this.on_field_change(field, value, cx);
                    }
                },
            ));
        }
        for (state, field) in [
            (&headers, DraftField::Headers),
            (&body, DraftField::Body),
            (&decoded, DraftField::Decoded),
        ] {
            subscriptions.push(cx.subscribe_in(
                state,
                window,
                move |this, state, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        let value = state.read(cx).value().to_string();
                        this.on_field_change(field, value, cx);
                    }
                },
            ));
        }

        let ticker = cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });

        let decoder = Some(bridge_gate_decoder(bridge.clone()));
        window.set_window_title("Breakpoints");
        let mut this = Self {
            model,
            bridge,
            store,
            decoder,
            url,
            method,
            status,
            event,
            event_id,
            retry,
            headers,
            body,
            decoded,
            request_body,
            request_body_key: None,
            loaded_token: None,
            show_headers: false,
            show_request_headers: false,
            expanded_events: HashSet::new(),
            request_split: SplitterState::new(
                SplitterAxis::Vertical,
                request_pane_default(zoom::logical(window.viewport_size().width)),
                REQUEST_PANE_MIN,
                request_pane_max(zoom::logical(window.viewport_size().width)),
            ),
            request_split_focus: cx.focus_handle(),
            edit_scroll: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _ticker: ticker,
            context_loading: HashSet::new(),
            _close: None,
            _subscriptions: subscriptions,
        };
        this.after_change(window, cx);
        this
    }

    /// Install the response-body decoder (enables "Decoded body").
    pub fn set_decoder(&mut self, decoder: Option<GateDecoder>, cx: &mut Context<Self>) {
        self.decoder = decoder;
        cx.notify();
    }

    /// Deep link (`#gate=<token>`) or a routed arrival.
    pub fn select_gate(&mut self, token: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.model.select(token);
        self.after_change(window, cx);
    }

    pub fn model(&self) -> &PausedModel {
        &self.model
    }

    /// Close guard, rechecking the store's latest pending gates.
    pub fn can_close_without_prompt(&self, store: &AppStore) -> bool {
        self.model.can_close_without_prompt(&store.snapshot.pending)
    }

    fn nudge_request_split(&mut self, delta: f32, window: &Window, cx: &mut Context<Self>) {
        if !self.request_split_focus.is_focused(window) {
            return;
        }
        self.request_split.max = request_pane_max(zoom::logical(window.viewport_size().width));
        self.request_split.nudge(delta);
        cx.notify();
    }

    fn on_request_split_move(
        &mut self,
        event: &DragMoveEvent<RequestSplitDrag>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.request_split.max = request_pane_max(zoom::logical(window.viewport_size().width));
        if !self.request_split.is_dragging() {
            self.request_split.begin(event.event.position);
        }
        if self.request_split.update(event.event.position).is_some() {
            cx.notify();
        }
    }

    fn commit_request_split(&mut self, cx: &mut Context<Self>) {
        if self.request_split.end().is_some() {
            cx.notify();
        }
    }

    fn after_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_context(window, cx);
        self.sync_inputs(window, cx);
        self.sync_request_body(window, cx);
        self.schedule_auto_close(window, cx);
        cx.notify();
    }

    fn load_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.model.current() else {
            return;
        };
        let gate = entry.gate;
        if gate.stage == "request"
            || self.model.contexts.contains_key(&gate.token)
            || !self.context_loading.insert(gate.token.clone())
        {
            return;
        }
        let gate = gate.clone();
        let token = gate.token.clone();
        let bridge = self.bridge.clone();
        let task = cx.background_executor().spawn(async move {
            match bridge.get_record_detail(gate.record_id.clone()) {
                Ok(Some(record)) => Ok(GateContext::from_record(&record, &gate)),
                _ => Err("Context unavailable".to_string()),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let context = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.context_loading.remove(&token);
                if this.model.entry(&token).is_some() {
                    this.model.contexts.insert(token, context);
                    this.sync_request_body(window, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Keep [`Self::request_body`] in sync with the selected gate's request context without
    /// replacing the text on every 1 s wait tick.
    fn sync_request_body(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.model.selected.as_ref().map(|token| {
            (
                token.clone(),
                matches!(self.model.contexts.get(token), Some(Ok(_))),
            )
        });
        if self.request_body_key == key {
            return;
        }
        self.request_body_key = key;
        let (text, language, folding) = match self
            .model
            .selected
            .as_deref()
            .and_then(|t| self.model.contexts.get(t))
        {
            Some(Ok(context)) => {
                let request = context.request.clone().unwrap_or_default();
                if request.body_unavailable == Some(true) {
                    (
                        request
                            .body_unavailable_reason
                            .unwrap_or_else(|| "Body unavailable".into()),
                        "plaintext",
                        false,
                    )
                } else if request.body.is_empty() {
                    (String::new(), "plaintext", false)
                } else {
                    let prepared = prepare_json(&request.body);
                    let content_type = request
                        .headers
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
                        .map(|(_, value)| value.as_str());
                    let language = language_for(content_type, prepared.is_json);
                    let folding = prepared.text.len() <= FOLDING_LIMIT_BYTES;
                    (prepared.text, language, folding)
                }
            }
            _ => (String::new(), "plaintext", false),
        };
        self.request_body.update(cx, |editor, cx| {
            editor.set_highlighter(language, cx);
            editor.set_folding(folding, window, cx);
            editor.set_value(text, window, cx);
        });
    }

    /// Load the selected gate's draft into the inputs when the selection changed.
    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.selected == self.loaded_token {
            return;
        }
        self.loaded_token = self.model.selected.clone();
        self.show_headers = false;
        self.show_request_headers = false;
        self.expanded_events.clear();
        let draft = self
            .model
            .selected
            .as_deref()
            .and_then(|token| self.model.draft(token))
            .unwrap_or_default();
        for (state, value) in [
            (&self.url, draft.url),
            (&self.method, draft.method),
            (&self.status, draft.status),
            (&self.event, draft.event),
            (&self.event_id, draft.event_id),
            (&self.retry, draft.retry),
        ] {
            state.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        for (state, value) in [
            (&self.headers, draft.headers),
            (&self.body, draft.body),
            (&self.decoded, draft.decoded_text),
        ] {
            state.update(cx, |editor, cx| editor.set_value(value, window, cx));
        }
    }

    fn on_field_change(&mut self, field: DraftField, value: String, cx: &mut Context<Self>) {
        let Some(token) = self
            .loaded_token
            .clone()
            .filter(|token| self.model.selected.as_ref() == Some(token))
        else {
            return;
        };
        let changed = self.model.update_draft(&token, |draft| {
            let slot = match field {
                DraftField::Url => &mut draft.url,
                DraftField::Method => &mut draft.method,
                DraftField::Status => &mut draft.status,
                DraftField::Event => &mut draft.event,
                DraftField::EventId => &mut draft.event_id,
                DraftField::Retry => &mut draft.retry,
                DraftField::Headers => &mut draft.headers,
                DraftField::Body => &mut draft.body,
                DraftField::Decoded => &mut draft.decoded_text,
            };
            if *slot != value {
                *slot = value;
            }
        });
        if changed {
            cx.notify();
        }
    }

    fn resolve(&mut self, action: GateAction, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(Some((token, resolution))) = self.model.begin_resolution(action) else {
            cx.notify();
            return;
        };
        let bridge = self.bridge.clone();
        let resolve_token = token.clone();
        let task = cx
            .background_executor()
            .spawn(async move { bridge.resolve_gate(resolve_token, resolution) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let _ = this.model.finish_resolution(token, action, result);
                this.after_change(window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn reset_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(token) = self.model.selected.clone()
            && self.model.reset_draft(&token)
        {
            self.loaded_token = None;
            self.model.error.clear();
            self.after_change(window, cx);
        }
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(token) = self.model.selected.clone() {
            self.model.dismiss(&token);
            self.after_change(window, cx);
        }
    }

    fn format_body(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(token) = self.model.selected.clone() else {
            return;
        };
        let Some(draft) = self.model.draft(&token) else {
            return;
        };
        let formatted = prepare_json(&draft.body);
        if !formatted.is_json {
            self.model.error = "Not valid JSON".into();
        } else {
            self.model.error.clear();
            self.model
                .update_draft(&token, |draft| draft.body = formatted.text.clone());
            self.body.update(cx, |editor, cx| {
                editor.set_value(formatted.text, window, cx)
            });
        }
        cx.notify();
    }

    fn set_body_mode(&mut self, mode: BodyMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.busy {
            return;
        }
        let Some(token) = self.model.selected.clone() else {
            return;
        };
        if mode == BodyMode::Decoded
            && self
                .model
                .draft(&token)
                .is_some_and(|draft| draft.decoded.is_none())
        {
            let Some(decoder) = self.decoder.clone() else {
                return;
            };
            self.model.busy = true;
            let decode_token = token.clone();
            let task = cx
                .background_executor()
                .spawn(async move { decoder(&decode_token) });
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.model.busy = false;
                    let selected = this.model.selected.as_ref() == Some(&token);
                    match result {
                        Ok(decoded) => {
                            let text = decoded.body.clone();
                            let updated = this.model.update_draft(&token, |draft| {
                                draft.decoded = Some(decoded);
                                draft.decoded_text = text.clone();
                                draft.body_mode = mode;
                            });
                            if selected && updated {
                                this.decoded
                                    .update(cx, |editor, cx| editor.set_value(text, window, cx));
                                this.model.error.clear();
                            }
                        }
                        Err(message) if selected => this.model.error = message,
                        Err(_) => {}
                    }
                    cx.notify();
                });
            })
            .detach();
            cx.notify();
            return;
        }
        self.model
            .update_draft(&token, |draft| draft.body_mode = mode);
        cx.notify();
    }

    fn discard_decoded(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = self.model.selected.clone() {
            self.model.update_draft(&token, |draft| {
                draft.decoded = None;
                draft.decoded_text.clear();
                draft.body_mode = BodyMode::Raw;
            });
            cx.notify();
        }
    }

    /// Close once the last held gate is handled and a fresh engine read agrees.
    fn schedule_auto_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.model.auto_close_candidate() {
            self._close = None;
            return;
        }
        if self._close.is_some() {
            return;
        }
        let bridge = self.bridge.clone();
        self._close = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(CLOSE_SETTLE).await;
            let fresh_empty = cx
                .background_executor()
                .spawn(async move {
                    bridge
                        .snapshot()
                        .is_ok_and(|snapshot| snapshot.pending.is_empty())
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this._close = None;
                if this.model.auto_close_candidate() && fresh_empty {
                    close_current_window(window, cx);
                }
            });
        }));
    }

    // --- rendering -----------------------------------------------------------

    fn render_rail(&self, palette: &StreamglassPalette, cx: &mut Context<Self>) -> AnyElement {
        let now = now_ms();
        let mono = mono_font(cx);
        let rows = self
            .model
            .entries()
            .into_iter()
            .map(|GateEntry { gate, ended }| {
                let token = gate.token.clone();
                let selected = self.model.selected.as_deref() == Some(gate.token.as_str());
                let (host, path) = split_url(&gate_url(gate));
                let device = self.model.devices.get(&gate.record_id).cloned();
                let title = [
                    Some(format!("{host}{path}")),
                    device,
                    ended.map(|e| format!("Disconnected: {}", e.reason)),
                ]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
                let wait: AnyElement = match ended {
                    Some(_) => div()
                        .flex()
                        .items_center()
                        .gap(px(3.0))
                        .text_color(Hsla::from(palette.q_warn))
                        .child(Icon::new(IconName::Unplug).size(px(11.0)))
                        .child("Disconnected")
                        .into_any_element(),
                    None => div()
                        .child(format_wait(now - gate.paused_at.unwrap_or(now)))
                        .into_any_element(),
                };
                div()
                    .id(SharedString::from(format!("paused-item-{token}")))
                    .h(px(metrics::PAUSED_ROW_HEIGHT))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(Hsla::from(palette.line_subtle))
                    .when(selected, |row| row.bg(Hsla::from(palette.selection)))
                    .when(!selected, |row| {
                        row.hover(|style| style.bg(Hsla::from(palette.hover)))
                    })
                    .when(ended.is_some(), |row| row.opacity(0.75))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(title.clone()).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.select_gate(&token, window, cx)
                    }))
                    .child(
                        div()
                            .flex_none()
                            .font_family(mono.clone())
                            .text_size(px(typography::CELL_METHOD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Hsla::from(palette.accent))
                            .child(gate_method(gate)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(typography::CELL_PATH))
                            .font_weight(FontWeight::MEDIUM)
                            .child(if path.is_empty() {
                                "/".to_string()
                            } else {
                                path
                            }),
                    )
                    .child(stage_badge(&gate.stage, true, palette))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(typography::CELL_TIME))
                            .text_color(Hsla::from(palette.muted))
                            .child(wait),
                    )
            });
        div()
            .id("paused-list")
            .w(px(LIST_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .bg(Hsla::from(palette.sidebar))
            .border_r_1()
            .border_color(Hsla::from(palette.line))
            .children(rows)
            .into_any_element()
    }

    fn render_request_pane(
        &self,
        token: &str,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = mono_font(cx);
        let muted = Hsla::from(palette.muted);
        let lock = Icon::new(IconName::Lock).size(px(11.0));
        let body: AnyElement = match self.model.contexts.get(token) {
            None => div().text_color(muted).child("Loading…").into_any_element(),
            Some(Err(message)) => div()
                .text_color(muted)
                .child(message.clone())
                .into_any_element(),
            Some(Ok(context)) => {
                let request = context.request.clone().unwrap_or_default();
                let open = self.show_request_headers;
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(typography::H3))
                                    .text_color(Hsla::from(palette.text_secondary))
                                    .child("Body"),
                            )
                            .child(
                                Button::new("copy-request-body")
                                    .label("Copy")
                                    .icon(Icon::new(IconName::Copy))
                                    .small()
                                    .ghost()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                        let text = this.request_body.read(cx).value().to_string();
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    })),
                            ),
                    )
                    .child(
                        div().flex_1().min_h(px(160.0)).child(
                            editor_support::wrap_editor(
                                &self.request_body,
                                Editor::new(&self.request_body)
                                    .readonly(true)
                                    .h(relative(1.0))
                                    .border_color(Hsla::from(palette.line_strong))
                                    .aria_label("Request body"),
                                None,
                            )
                            .h_full(),
                        ),
                    )
                    .child(
                        div().flex_none().child(
                            disclosure(
                                "request-headers",
                                format!("Headers ({})", request.headers.len()),
                                open,
                                palette,
                            )
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, _w, cx| {
                                    this.show_request_headers = !this.show_request_headers;
                                    cx.notify();
                                },
                            )),
                        ),
                    )
                    .when(open, |pane| {
                        pane.child(
                            div()
                                .id("request-headers-list")
                                .flex_none()
                                .max_h(px(180.0))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .children(request.headers.iter().map(|(name, value)| {
                                    div()
                                        .flex()
                                        .gap(px(8.0))
                                        .font_family(mono.clone())
                                        .text_size(px(typography::H3))
                                        .child(
                                            div().flex_none().text_color(muted).child(name.clone()),
                                        )
                                        .child(div().flex_1().min_w_0().child(value.clone()))
                                })),
                        )
                    })
                    .into_any_element()
            }
        };
        div()
            .id("editor-request-pane")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(14.0))
            .bg(Hsla::from(palette.panel))
            .child(section_heading("Request", lock, palette))
            .child(body)
            .into_any_element()
    }

    fn render_event_history(
        &self,
        token: &str,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = mono_font(cx);
        let muted = Hsla::from(palette.muted);
        let context = self.model.contexts.get(token);
        let count = match context {
            Some(Ok(context)) if context.event_count as usize != context.events.len() => {
                format!("{}/{}", context.events.len(), context.event_count)
            }
            Some(Ok(context)) => context.events.len().to_string(),
            _ => "0".into(),
        };
        let list: AnyElement =
            match context {
                None => div().text_color(muted).child("Loading…").into_any_element(),
                Some(Err(message)) => div()
                    .text_color(muted)
                    .child(message.clone())
                    .into_any_element(),
                Some(Ok(context)) if context.events.is_empty() => {
                    div().text_color(muted).child("None").into_any_element()
                }
                Some(Ok(context)) => div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(context.events.iter().enumerate().map(|(index, event)| {
                        let open = self.expanded_events.contains(&index);
                        let number = if event.sequence > 0 {
                            event.sequence
                        } else {
                            index as u64 + 1
                        };
                        let time = event
                            .received_at
                            .and_then(crate::state::started_at_ms)
                            .map(crate::state::format_request_time)
                            .unwrap_or_default();
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id(SharedString::from(format!("sse-history-{index}")))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .px(px(6.0))
                                    .h(px(24.0))
                                    .rounded(px(radii::BADGE))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(Hsla::from(palette.hover)))
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                        if !this.expanded_events.remove(&index) {
                                            this.expanded_events.insert(index);
                                        }
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(if open {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(11.0))
                                        .text_color(muted),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_color(muted)
                                            .child(format!("{number:03}")),
                                    )
                                    .child(div().font_weight(FontWeight::SEMIBOLD).child(
                                        event.event.clone().unwrap_or_else(|| "message".into()),
                                    ))
                                    .when_some(event.id.clone(), |row, id| {
                                        row.child(div().text_color(muted).child(format!("ID {id}")))
                                    })
                                    .child(
                                        div()
                                            .ml_auto()
                                            .text_color(muted)
                                            .text_size(px(typography::CELL_TIME))
                                            .child(time),
                                    ),
                            )
                            .when(open, |item| {
                                item.child(code_block(
                                    prepare_json(event.data.as_deref().unwrap_or("")).text,
                                    mono.clone(),
                                    palette,
                                ))
                            })
                    }))
                    .into_any_element(),
            };
        let warning = context
            .and_then(|c| c.as_ref().ok())
            .and_then(|c| c.capture_warning.clone());
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pb(px(10.0))
            .border_b_1()
            .border_color(Hsla::from(palette.line_subtle))
            .child(section_heading("Previous SSE events", count, palette))
            .when_some(warning, |section, warning| {
                section.child(
                    div()
                        .text_size(px(typography::H3))
                        .text_color(Hsla::from(palette.q_warn))
                        .child(warning),
                )
            })
            .child(list)
            .into_any_element()
    }

    fn render_editor(
        &self,
        entry: GateEntry<'_>,
        draft: &GateDraft,
        palette: &StreamglassPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let gate = entry.gate;
        let ended = entry.ended;
        let read_only = ended.is_some() || self.model.busy;
        let mono = mono_font(cx);
        let muted = Hsla::from(palette.muted);
        let stage = gate.stage.as_str();
        let unavailable = body_unavailable(gate);

        let held: AnyElement = match ended {
            Some(_) => {
                pill(IconName::Unplug, "Disconnected", palette.q_warn.into()).into_any_element()
            }
            None => pill(IconName::Pause, "Held", palette.accent.into()).into_any_element(),
        };
        let context_box = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(radii::BADGE))
            .border_1()
            .border_color(Hsla::from(palette.line))
            .bg(Hsla::from(palette.panel))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .font_family(mono.clone())
                            .text_size(px(typography::CELL_METHOD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Hsla::from(palette.accent))
                            .child(gate_method(gate)),
                    )
                    .child(stage_badge(stage, false, palette))
                    .child(held)
                    .child(
                        div()
                            .ml_auto()
                            .font_family(mono.clone())
                            .text_size(px(typography::H3))
                            .text_color(muted)
                            .truncate()
                            .child(gate.record_id.clone()),
                    ),
            )
            .child(
                div()
                    .font_family(mono.clone())
                    .text_size(px(typography::H3))
                    .truncate()
                    .child({
                        let url = gate_url(gate);
                        if url.is_empty() {
                            draft.url.clone()
                        } else {
                            url
                        }
                    }),
            );

        let ended_alert = ended.map(|ended| {
            let hint = if is_disconnect(&ended.reason) { " Usually the app’s or server’s own timeout: continue sooner, or raise the app timeout while debugging." } else { "" };
            div()
                .flex()
                .gap(px(8.0))
                .p(px(10.0))
                .border_l(px(3.0))
                .border_color(Hsla::from(palette.q_warn))
                .bg(Hsla::from(palette.raised))
                .child(Icon::new(IconName::Unplug).size(px(15.0)).text_color(Hsla::from(palette.q_warn)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Connection closed after {} paused. {}", format_wait(ended.paused_ms), ended_consequence(stage))))
                        .child(div().text_color(Hsla::from(palette.text_secondary)).child(format!("{}.{hint} Your edits are kept below, read-only, and were not sent.", ended.reason))),
                )
        });

        // The field column fills the pane so the body editor can take the remaining height.
        let mut fields = div().flex_1().min_h_0().flex().flex_col().gap(px(14.0));
        match stage {
            "request" => {
                fields = fields
                    .child(
                        field(
                            "URL",
                            div().font_family(mono.clone()).child(bordered_input(
                                Input::new(&self.url).disabled(read_only),
                                palette,
                            )),
                            palette,
                        )
                        .flex_none(),
                    )
                    .child(
                        field(
                            "Method",
                            bordered_input(Input::new(&self.method).disabled(read_only), palette),
                            palette,
                        )
                        .flex_none(),
                    );
            }
            "response" => {
                fields = fields.child(
                    field(
                        "Status code",
                        div().w(px(160.0)).child(bordered_input(
                            Input::new(&self.status).disabled(read_only),
                            palette,
                        )),
                        palette,
                    )
                    .flex_none(),
                );
            }
            _ => {
                fields = fields
                    .child(
                        field(
                            "Event type",
                            bordered_input(Input::new(&self.event).disabled(read_only), palette),
                            palette,
                        )
                        .flex_none(),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .gap(px(10.0))
                            .child(div().flex_1().child(field(
                                "ID",
                                bordered_input(
                                    Input::new(&self.event_id).disabled(read_only),
                                    palette,
                                ),
                                palette,
                            )))
                            .child(div().flex_1().child(field(
                                "Retry",
                                bordered_input(
                                    Input::new(&self.retry).disabled(read_only),
                                    palette,
                                ),
                                palette,
                            ))),
                    );
            }
        }
        let line_strong = Hsla::from(palette.line_strong);

        let decoded_mode = draft.body_mode == BodyMode::Decoded && draft.decoded.is_some();
        let decode_offered = stage == "response"
            && !unavailable
            && (self.decoder.is_some() || draft.decoded.is_some())
            && !(ended.is_some() && draft.decoded.is_none());
        if decode_offered {
            let mut modes = div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    mode_button("body-raw", "Raw body", !decoded_mode)
                        .disabled(self.model.busy)
                        .when(!self.model.busy, |b| b.cursor_pointer())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.set_body_mode(BodyMode::Raw, window, cx)
                        })),
                )
                .child(
                    mode_button("body-decoded", "Decoded body", decoded_mode)
                        .disabled(self.model.busy)
                        .when(!self.model.busy, |b| b.cursor_pointer())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.set_body_mode(BodyMode::Decoded, window, cx)
                        })),
                );
            if let Some(decoded) = &draft.decoded {
                modes =
                    modes
                        .when(ended.is_none(), |row| {
                            row.child(
                                Button::new("discard-decoded")
                                    .label("Discard decoded")
                                    .small()
                                    .ghost()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                        this.discard_decoded(cx)
                                    })),
                            )
                        })
                        .child(div().text_size(px(typography::H3)).text_color(muted).child(
                            format!(
                                "{}{}",
                                decoded.warning,
                                if decoded.body != draft.decoded_text {
                                    " · edited"
                                } else {
                                    ""
                                }
                            ),
                        ));
            }
            fields = fields.child(div().flex_none().child(modes));
        }

        let body_label = if stage == "event" {
            "Event data"
        } else {
            "Body"
        };
        let label_text = |text: &'static str| {
            div()
                .text_size(px(typography::BASE))
                .text_color(Hsla::from(palette.text))
                .child(text)
        };
        // The editor stretches to the remaining pane height (min 260px) and scrolls inside.
        let body_editor: AnyElement = if decoded_mode {
            let editable = draft.decoded.as_ref().is_some_and(|d| d.editable);
            div()
                .flex_1()
                .min_h(px(260.0))
                .flex()
                .flex_col()
                .gap(px(7.0))
                .child(div().flex_none().child(label_text("Decoded response body")))
                .child(
                    div().flex_1().min_h(px(220.0)).child(
                        editor_support::wrap_editor(
                            &self.decoded,
                            Editor::new(&self.decoded)
                                .h(relative(1.0))
                                .border_color(line_strong)
                                .disabled(!editable || read_only)
                                .aria_label("Decoded response body"),
                            Some(self.edit_scroll.clone()),
                        )
                        .h_full(),
                    ),
                )
                .into_any_element()
        } else {
            let locked = unavailable || draft.decoded.is_some() || read_only;
            div()
                .flex_1()
                .min_h(px(260.0))
                .flex()
                .flex_col()
                .gap(px(7.0))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(label_text(body_label))
                        .child(
                            Button::new("format-json")
                                .label("Format JSON")
                                .small()
                                .tooltip("Unchanged JSON keeps its original bytes")
                                .disabled(locked)
                                .when(!locked, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.format_body(window, cx)
                                })),
                        ),
                )
                .child(
                    div().flex_1().min_h(px(220.0)).child(
                        editor_support::wrap_editor(
                            &self.body,
                            Editor::new(&self.body)
                                .h(relative(1.0))
                                .border_color(line_strong)
                                .disabled(locked)
                                .aria_label(body_label),
                            Some(self.edit_scroll.clone()),
                        )
                        .h_full(),
                    ),
                )
                .when(unavailable, |col| {
                    let reason = value_str(&gate.value, "bodyUnavailableReason")
                        .filter(|r| !r.is_empty())
                        .unwrap_or("Body unavailable")
                        .to_string();
                    col.child(
                        div()
                            .flex_none()
                            .text_size(px(typography::H3))
                            .text_color(muted)
                            .child(reason),
                    )
                })
                .into_any_element()
        };
        fields = fields.child(body_editor);

        if stage != "event" {
            let open = self.show_headers;
            fields = fields
                .child(
                    div().flex_none().child(
                        disclosure(
                            "gate-headers",
                            format!("Headers ({})", header_count(gate)),
                            open,
                            palette,
                        )
                        .on_click(cx.listener(
                            |this, _: &ClickEvent, _w, cx| {
                                this.show_headers = !this.show_headers;
                                cx.notify();
                            },
                        )),
                    ),
                )
                .when(open, |col| {
                    col.child(
                        field(
                            "Headers (JSON pairs)",
                            editor_support::wrap_editor(
                                &self.headers,
                                Editor::new(&self.headers)
                                    .h(px(150.0))
                                    .border_color(line_strong)
                                    .disabled(read_only)
                                    .aria_label("Headers (JSON pairs)"),
                                Some(self.edit_scroll.clone()),
                            ),
                            palette,
                        )
                        .flex_none(),
                    )
                });
        }

        let edit_pane = div()
            .id("editor-edit-pane")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(14.0))
            .overflow_y_scroll()
            .track_scroll(&self.edit_scroll)
            .when(stage == "event", |pane| {
                pane.child(self.render_event_history(&gate.token, palette, cx))
            })
            .child(section_heading(
                format!(
                    "{} {stage}",
                    if ended.is_some() { "Unsent" } else { "Paused" }
                ),
                div(),
                palette,
            ))
            .child(fields);

        let stacked = zoom::logical(window.viewport_size().width) <= STACK_WIDTH;
        let request_pane =
            (stage != "request").then(|| self.render_request_pane(&gate.token, palette, cx));
        // Resizable request context pane (drag, ←/→ when focused, double-click to reset).
        let request_splitter = (!stacked && request_pane.is_some()).then(|| {
            let this = cx.entity().downgrade();
            Splitter::new("request-splitter", SplitterAxis::Vertical)
                .dragging(self.request_split.is_dragging())
                .focus_handle(&self.request_split_focus)
                .key_context(contexts::SPLITTER_VERTICAL)
                .on_reset(move |_window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.request_split.reset();
                        cx.notify();
                    });
                })
                .render(RequestSplitDrag, palette)
        });
        let panes = div()
            .flex_1()
            .min_h_0()
            .flex()
            .when(stacked, |panes| panes.flex_col())
            .when_some(request_pane, |panes, pane| {
                panes.child(
                    div()
                        .flex_none()
                        .min_h_0()
                        .when(!stacked, |wrap| {
                            wrap.w(px(self.request_split.size)).h_full()
                        })
                        .when(stacked, |wrap| wrap.h(px(220.0)).border_b_1())
                        .border_color(Hsla::from(palette.line))
                        .flex()
                        .flex_col()
                        .child(pane),
                )
            })
            .children(request_splitter)
            .child(edit_pane);

        let dirty = ended.is_none() && draft.is_dirty(gate);
        let footer_bar =
            match ended {
                Some(_) => footer(palette)
                    .child(
                        div()
                            .mr_auto()
                            .text_color(muted)
                            .child("Nothing to continue or drop."),
                    )
                    .child(
                        Button::new("dismiss-ended")
                            .label("Dismiss")
                            .primary()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.dismiss(window, cx)
                            })),
                    ),
                None => footer(palette)
                    // "Reset draft" only exists while there is something to reset.
                    .when(dirty, |f| {
                        f.child(
                            Button::new("reset-draft")
                                .label("Reset draft")
                                .icon(Icon::new(IconName::RotateCcw))
                                .small()
                                .ghost()
                                .disabled(self.model.busy)
                                .when(!self.model.busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.reset_draft(window, cx)
                                })),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("drop-gate")
                            .label("Drop connection")
                            .danger()
                            .outline()
                            .disabled(self.model.busy)
                            .when(!self.model.busy, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.resolve(GateAction::Drop, window, cx)
                            })),
                    )
                    .child(
                        Button::new("continue-gate")
                            .label("Continue ⌘↵")
                            .primary()
                            .disabled(self.model.busy)
                            .when(!self.model.busy, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.resolve(GateAction::Continue, window, cx)
                            })),
                    ),
            };

        motion::fade_in(
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .p(px(14.0))
                        .pb(px(0.0))
                        .child(context_box)
                        .children(ended_alert),
                )
                .child(panes)
                .child(footer_bar),
            SharedString::from(format!("paused-editor-{}", gate.token)),
            160,
        )
        .into_any_element()
    }
}

fn pill(icon: IconName, label: &'static str, color: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .items_center()
        .gap(px(3.0))
        .px(px(6.0))
        .h(px(18.0))
        .rounded(px(radii::PILL))
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.12))
        .text_color(color)
        .text_size(px(typography::BADGE))
        .child(Icon::new(icon).size(px(10.0)))
        .child(label)
}

fn code_block(text: String, mono: SharedString, palette: &StreamglassPalette) -> gpui_kit::Div {
    div()
        .p(px(8.0))
        .rounded(px(radii::BADGE))
        .bg(Hsla::from(palette.input))
        .border_1()
        .border_color(Hsla::from(palette.line_subtle))
        .font_family(mono)
        .text_size(px(typography::H3))
        .child(text)
}

fn disclosure(
    id: &'static str,
    label: String,
    open: bool,
    palette: &StreamglassPalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(4.0))
        .cursor_pointer()
        .text_size(px(typography::H3))
        .text_color(Hsla::from(palette.text_secondary))
        .child(
            Icon::new(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size(px(11.0)),
        )
        .child(label)
}

fn mode_button(id: &'static str, label: &'static str, active: bool) -> Button {
    let button = Button::new(id).label(label).small();
    if active {
        button.primary()
    } else {
        button.ghost()
    }
}

impl Render for PausedWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let viewport_width = zoom::logical(window.viewport_size().width);
        self.request_split.max = request_pane_max(viewport_width);
        if self.request_split.is_dragging() && !cx.has_active_drag() {
            self.request_split.end();
        }
        if !self.request_split.is_dragging() {
            self.request_split.size = clamp_size(
                self.request_split.size,
                self.request_split.min,
                self.request_split.max,
            );
        }
        let error = (!self.model.error.is_empty()).then(|| {
            let dismiss = Button::new("dismiss-error")
                .label("Dismiss")
                .small()
                .ghost()
                .cursor_pointer()
                .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                    this.model.error.clear();
                    cx.notify();
                }))
                .into_any_element();
            banner(
                BannerTone::Error,
                self.model.error.clone(),
                vec![dismiss],
                &palette,
            )
        });

        let current = self
            .model
            .current()
            .map(|entry| (entry.gate.clone(), entry.ended.cloned()));
        let detail: AnyElement = if !self.model.loaded {
            div()
                .p(px(16.0))
                .text_color(Hsla::from(palette.muted))
                .child("Connecting…")
                .into_any_element()
        } else if let Some((gate, ended)) = current {
            let draft = self
                .model
                .draft(&gate.token)
                .unwrap_or_else(|| GateDraft::for_gate(&gate));
            self.render_editor(
                GateEntry {
                    gate: &gate,
                    ended: ended.as_ref(),
                },
                &draft,
                &palette,
                window,
                cx,
            )
        } else {
            let notice = (!self.model.notice.is_empty())
                .then(|| SharedString::from(self.model.notice.clone()));
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(empty_state(
                    IconName::CirclePause,
                    "Nothing paused",
                    notice,
                    &palette,
                ))
                .into_any_element()
        };

        let _ = &self.store;
        window_drag_root(div().id("paused-window"))
            .key_context(contexts::PAUSED_WINDOW)
            .track_focus(&self.focus_handle)
            .on_action(
                cx.listener(|this, _: &actions::SplitterIncrease, window, cx| {
                    this.nudge_request_split(metrics::SPLITTER_KEY_STEP, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::SplitterDecrease, window, cx| {
                    this.nudge_request_split(-metrics::SPLITTER_KEY_STEP, window, cx)
                }),
            )
            .on_drag_move(cx.listener(
                |this, event: &DragMoveEvent<RequestSplitDrag>, window, cx| {
                    this.on_request_split_move(event, window, cx)
                },
            ))
            .on_drop(
                cx.listener(|this, _: &RequestSplitDrag, _window, cx| {
                    this.commit_request_split(cx)
                }),
            )
            .on_action(cx.listener(|this, _: &actions::ContinueGate, window, cx| {
                if this
                    .model
                    .current()
                    .is_some_and(|entry| entry.ended.is_none())
                {
                    this.resolve(GateAction::Continue, window, cx);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(Hsla::from(palette.bg))
            .text_color(Hsla::from(palette.text))
            .text_size(px(typography::BASE))
            .child(window_header(
                "Breakpoints",
                div().child(self.model.summary()),
                &palette,
            ))
            .children(error)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(
                        zoom::logical(window.viewport_size().width) <= STACK_WIDTH,
                        |layout| layout.flex_col(),
                    )
                    .child(self.render_rail(&palette, cx))
                    .child(div().flex_1().min_w_0().min_h_0().child(detail)),
            )
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{EngineSnapshot, MockBridge, synthetic_row};
    use serde_json::json;

    fn gate(token: &str, record: &str, stage: &str, paused_at: i64, value: Value) -> PendingGate {
        PendingGate {
            token: token.into(),
            record_id: record.into(),
            stage: stage.into(),
            value,
            url: Some("https://api.example.test/v1/items?q=1".into()),
            method: Some("POST".into()),
            matched_rules: Vec::new(),
            paused_at: Some(paused_at),
        }
    }

    fn request_gate(token: &str, paused_at: i64) -> PendingGate {
        gate(
            token,
            &format!("rec-{token}"),
            "request",
            paused_at,
            json!({"url": "https://api.example.test/v1/items", "method": "POST", "headers": [["Accept", "*/*"]], "body": "{\"a\":1}"}),
        )
    }

    fn row(id: &str, state: &str, error: Option<&str>) -> StateRow {
        let mut row = synthetic_row(id, "POST", "https://api.example.test/v1/items", 1.0);
        row.state = state.into();
        row.error = error.map(str::to_string);
        row
    }

    fn mock(pending: Vec<PendingGate>) -> MockBridge {
        MockBridge::new("/tmp/streamglass-paused-tests").with_snapshot(EngineSnapshot {
            pending,
            ..EngineSnapshot::default()
        })
    }

    #[test]
    fn request_pane_is_clamped_between_220px_and_55_percent() {
        // 1260px window: 1000px editor area -> 550px max.
        assert_eq!(request_pane_max(1260.0), 550.0);
        // Very narrow windows keep the minimum instead of a negative range.
        assert_eq!(request_pane_max(400.0), REQUEST_PANE_MIN);
        // The request pane starts at 45% of the editor area, inside the limits.
        assert_eq!(request_pane_default(1260.0), 450.0);
        assert_eq!(request_pane_default(400.0), REQUEST_PANE_MIN);
        let mut split = SplitterState::new(
            SplitterAxis::Vertical,
            300.0,
            REQUEST_PANE_MIN,
            request_pane_max(1260.0),
        );
        assert_eq!(split.size, 300.0);
        split.begin(gpui_kit::Point {
            x: px(600.0),
            y: px(10.0),
        });
        assert_eq!(
            split.update(gpui_kit::Point {
                x: px(700.0),
                y: px(10.0)
            }),
            Some(400.0)
        );
        assert_eq!(
            split.update(gpui_kit::Point {
                x: px(2000.0),
                y: px(10.0)
            }),
            Some(550.0)
        );
        assert_eq!(
            split.update(gpui_kit::Point {
                x: px(0.0),
                y: px(10.0)
            }),
            Some(220.0)
        );
        assert_eq!(split.reset(), 300.0);
    }

    #[test]
    fn format_wait_and_split_url() {
        assert_eq!(format_wait(-5), "0s");
        assert_eq!(format_wait(42_000), "42s");
        assert_eq!(format_wait(185_000), "3m 05s");
        assert_eq!(format_wait(3_720_000), "1h 02m");
        assert_eq!(
            split_url("https://api.example.test/v1/items?q=1"),
            ("api.example.test".into(), "/v1/items?q=1".into())
        );
        assert_eq!(split_url("not a url"), (String::new(), "not a url".into()));
        assert!(is_disconnect("Client disconnected"));
        assert_eq!(
            ended_consequence("event"),
            "The device can no longer receive this event."
        );
    }

    #[test]
    fn entries_sort_oldest_first_and_select_first() {
        let mut model = PausedModel::new(None);
        model.apply_snapshot(&[request_gate("b", 20), request_gate("a", 10)], &[], 30);
        let order: Vec<_> = model
            .entries()
            .iter()
            .map(|e| e.gate.token.clone())
            .collect();
        assert_eq!(order, ["a", "b"]);
        assert_eq!(model.selected.as_deref(), Some("a"));
        assert_eq!(model.summary(), "2 paused");
    }

    #[test]
    fn draft_persists_across_selection_and_disconnect_until_dismissed() {
        let mut model = PausedModel::new(None);
        let a = request_gate("a", 10);
        let b = request_gate("b", 20);
        model.apply_snapshot(
            &[a.clone(), b.clone()],
            &[row("rec-a", "paused", None), row("rec-b", "paused", None)],
            30,
        );
        assert!(model.update_draft("a", |d| d.url = "https://edited.example.test/".into()));
        model.select("b");
        model.select("a");
        assert_eq!(
            model.draft("a").unwrap().url,
            "https://edited.example.test/"
        );

        // Gate `a` vanishes and its flow errors: disconnected, draft kept and read-only.
        model.apply_snapshot(
            &[b.clone()],
            &[
                row("rec-a", "error", Some("Client disconnected")),
                row("rec-b", "paused", None),
            ],
            5_010,
        );
        assert_eq!(model.lost.len(), 1);
        assert_eq!(model.lost[0].paused_ms, 5_000);
        assert_eq!(model.summary(), "1 paused · 1 disconnected");
        assert_eq!(model.selected.as_deref(), Some("a"));
        assert!(model.current().unwrap().ended.is_some());
        assert_eq!(
            model.draft("a").unwrap().url,
            "https://edited.example.test/"
        );
        assert!(!model.update_draft("a", |d| d.url = "x".into()));
        assert!(!model.reset_draft("a"));

        // Later snapshots keep it; resolving a disconnected gate is a no-op.
        model.apply_snapshot(&[b.clone()], &[row("rec-a", "error", None)], 6_000);
        assert_eq!(
            model.draft("a").unwrap().url,
            "https://edited.example.test/"
        );
        let bridge = mock(vec![b.clone()]);
        model.resolve(&bridge, GateAction::Continue).unwrap();
        assert!(bridge.calls().iter().all(|call| call != "resolve_gate"));

        model.dismiss("a");
        assert!(model.lost.is_empty() && !model.drafts.contains_key("a"));
        assert_eq!(model.selected.as_deref(), Some("b"));
    }

    #[test]
    fn vanished_gate_without_error_is_not_disconnected() {
        let mut model = PausedModel::new(None);
        model.apply_snapshot(
            &[request_gate("a", 10)],
            &[row("rec-a", "paused", None)],
            20,
        );
        model.update_draft("a", |d| d.method = "PUT".into());
        model.apply_snapshot(&[], &[row("rec-a", "complete", None)], 30);
        assert!(model.lost.is_empty() && model.drafts.is_empty());
        assert_eq!(model.selected, None);
    }

    #[test]
    fn request_edits_continue_and_select_next() {
        let a = request_gate("a", 10);
        let b = request_gate("b", 20);
        let bridge = mock(vec![a.clone(), b.clone()]);
        let mut model = PausedModel::new(Some("a".into()));
        model.apply_snapshot(&[a.clone(), b.clone()], &[], 30);
        model.update_draft("a", |d| {
            d.method = "PUT".into();
            d.headers = "[[\"X-Test\", \"1\"]]".into();
        });
        let resolution = model.draft("a").unwrap().continue_resolution(&a).unwrap();
        let GateResolution::Continue {
            value: Some(value),
            decoded: None,
            ..
        } = resolution
        else {
            panic!("continue")
        };
        assert_eq!(value["method"], "PUT");
        assert_eq!(value["headers"], json!([["X-Test", "1"]]));
        assert_eq!(
            value["body"], "{\"a\":1}",
            "unchanged formatted body keeps original bytes"
        );

        model.resolve(&bridge, GateAction::Continue).unwrap();
        assert_eq!(model.notice, "Traffic continued.");
        assert_eq!(model.selected.as_deref(), Some("b"));
        assert!(bridge.calls().contains(&"resolve_gate".to_string()));
    }

    #[test]
    fn invalid_headers_block_continue() {
        let a = request_gate("a", 10);
        let bridge = mock(vec![a.clone()]);
        let mut model = PausedModel::new(None);
        model.apply_snapshot(&[a.clone()], &[], 20);
        model.update_draft("a", |d| d.headers = "{}".into());
        assert!(model.resolve(&bridge, GateAction::Continue).is_err());
        assert!(model.error.starts_with("Headers must be JSON pairs"));
        assert!(model.resolve(&bridge, GateAction::Drop).is_ok());
        assert_eq!(model.notice, "Connection dropped.");
    }

    #[test]
    fn response_status_and_decoded_edit() {
        let g = gate(
            "r",
            "rec-r",
            "response",
            10,
            json!({"statusCode": 200, "headers": [], "body": "raw"}),
        );
        let mut draft = GateDraft::for_gate(&g);
        assert_eq!(draft.status, "200");
        draft.status = "700".into();
        assert_eq!(draft.continue_resolution(&g).unwrap_err(), STATUS_ERROR);
        draft.status = "404".into();
        draft.body = "changed".into();
        draft.decoded = Some(DecodedBody {
            codec_id: "c1".into(),
            body: "{}".into(),
            warning: String::new(),
            editable: true,
        });
        draft.decoded_text = "{\"x\":1}".into();
        let GateResolution::Continue {
            value: Some(value),
            decoded: Some(decoded),
            ..
        } = draft.continue_resolution(&g).unwrap()
        else {
            panic!("continue")
        };
        assert_eq!(value["statusCode"], 404);
        assert_eq!(value["body"], "changed");
        assert_eq!(
            decoded,
            DecodedGateEdit {
                codec_id: "c1".into(),
                body: "{\"x\":1}".into()
            }
        );

        let switching = gate(
            "s",
            "rec-s",
            "response",
            10,
            json!({"statusCode": 101, "headers": []}),
        );
        let mut draft = GateDraft::for_gate(&switching);
        draft.status = "101".into();
        assert!(draft.continue_resolution(&switching).is_ok());
    }

    #[test]
    fn event_stage_edits_type_id_retry_and_data() {
        let g = gate(
            "e",
            "rec-e",
            "event",
            10,
            json!({"event": "tick", "data": "{\"n\":1}", "id": "7", "sequence": 3}),
        );
        let mut draft = GateDraft::for_gate(&g);
        assert_eq!(
            (
                draft.event.as_str(),
                draft.event_id.as_str(),
                draft.body.as_str()
            ),
            ("tick", "7", "{\n  \"n\": 1\n}")
        );
        let GateResolution::Continue {
            value: Some(value), ..
        } = draft.continue_resolution(&g).unwrap()
        else {
            panic!()
        };
        assert_eq!(value["data"], "{\"n\":1}");
        draft.event = "done".into();
        draft.event_id.clear();
        draft.retry = "abc".into();
        assert_eq!(draft.continue_resolution(&g).unwrap_err(), RETRY_ERROR);
        draft.retry = "1500".into();
        let GateResolution::Continue {
            value: Some(value), ..
        } = draft.continue_resolution(&g).unwrap()
        else {
            panic!()
        };
        assert_eq!(value["event"], "done");
        assert_eq!(value["retry"], 1500);
        assert!(value.get("id").is_none());
        assert!(draft.is_dirty(&g));
    }

    #[test]
    fn context_filters_prior_events() {
        let g = gate("e", "rec-e", "event", 10, json!({"sequence": 3}));
        let mut record: CaptureRecord = serde_json::from_value(json!({
            "id": "rec-e", "url": "https://api.example.test/sse", "method": "GET", "startedAt": 1.0, "state": "streaming", "eventCount": 4,
            "request": {"headers": [["Accept", "text/event-stream"]], "body": ""},
        }))
        .unwrap();
        record.events = (1..=4)
            .map(|sequence| SseEvent {
                sequence,
                ..serde_json::from_value(json!({})).unwrap()
            })
            .collect();
        let context = GateContext::from_record(&record, &g);
        assert_eq!(
            context
                .events
                .iter()
                .map(|e| e.sequence)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(context.event_count, 4);
        assert_eq!(context.request.unwrap().headers.len(), 1);
    }

    #[test]
    fn reset_draft_restores_gate_value() {
        let a = request_gate("a", 10);
        let mut model = PausedModel::new(None);
        model.apply_snapshot(&[a.clone()], &[], 20);
        model.update_draft("a", |d| d.method = "DELETE".into());
        assert!(model.draft("a").unwrap().is_dirty(&a));
        assert!(model.reset_draft("a"));
        assert_eq!(model.draft("a").unwrap(), GateDraft::for_gate(&a));
    }

    #[test]
    fn close_guard_rechecks_pending_gates() {
        let a = request_gate("a", 10);
        let b = request_gate("b", 20);
        let bridge = mock(vec![a.clone(), b.clone()]);
        let mut model = PausedModel::new(None);
        model.apply_snapshot(&[a.clone(), b.clone()], &[], 30);
        assert!(!model.can_close_without_prompt(&[a.clone(), b.clone()]));
        model.resolve(&bridge, GateAction::Drop).unwrap();
        // `a` resolved here but the store has not caught up; `b` still holds traffic.
        assert!(!model.can_close_without_prompt(&[a.clone(), b.clone()]));
        assert!(!model.auto_close_candidate());
        model.resolve(&bridge, GateAction::Continue).unwrap();
        assert!(model.can_close_without_prompt(&[a.clone(), b.clone()]));
        // A new gate arriving after the last resolve blocks closing again.
        assert!(!model.can_close_without_prompt(&[request_gate("c", 40)]));
        model.apply_snapshot(&[], &[], 50);
        assert!(model.can_close_without_prompt(&[]));
        assert!(model.auto_close_candidate());
    }

    #[test]
    fn window_opened_with_nothing_paused_does_not_auto_close() {
        let mut model = PausedModel::new(None);
        model.apply_snapshot(&[], &[], 10);
        assert!(!model.auto_close_candidate());
        assert_eq!(model.summary(), "Nothing paused");
    }
}
