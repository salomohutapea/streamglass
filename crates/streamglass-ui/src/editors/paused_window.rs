//! Live Breakpoints window (`F/PausedWindow.tsx`, spec §3.C).
//!
//! [`PausedModel`] is the GPUI-free state machine, unit tested against
//! [`crate::bridge::MockBridge`]: the oldest-first gate list, per-token [`GateDraft`]s, gates
//! whose connection ended while paused (kept in place, read-only, until dismissed), selection
//! that moves to the next oldest gate when the current one goes away, gate resolution through
//! `UiBackendBridge::resolve_gate`, and the close guard.
//!
//! [`PausedWindow`] is the view: a 300px rail of paused gates and the stage-aware editor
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
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseDownEvent, ParentElement as _, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div, relative,
};
use serde_json::Value;
use streamglass_core::{
    CaptureRecord, DecodedGateEdit, GateResolution, HttpMessage, PendingGate, SseEvent, StateRow,
};

use super::json_body::{
    JsonBodyStatus, body_text, editable_body, format_header_pairs, header_pairs_equal_json,
    header_pairs_value, inspect_json_body, parse_header_pairs, prepare_json, resolved_body,
    serialize_header_pairs,
};
use super::widgets::{
    banner, bordered_input, bordered_input_invalid, empty_state, field, field_error, footer,
    method_color_selected, mono_font, section_heading, segmented_frame, stage_badge,
    stage_badge_selected, stage_of, window_header,
};
use crate::actions::{self, contexts};
use crate::bridge::{BridgeError, BridgeResult, SharedBridge, UiBackendBridge};
use crate::components::editor_support;
use crate::components::splitter::clamp_size;
use crate::components::{
    DialogFooter, DialogFrame, DialogHeader, Splitter, SplitterAxis, SplitterState,
    TooltipText as _, cancel_button, close_current_window, disclosure_header, motion,
    window_drag_root,
};
use crate::inspector::json_format::{FOLDING_LIMIT_BYTES, language_for};
use crate::state::AppStore;
use crate::theme::{
    ActiveStreamglassTheme, BannerTone, StreamglassPalette, metrics, motion as theme_motion, radii,
    space, typography,
};

/// Invisible settle before auto-closing, so a follow-up response/event gate stays in this window.
pub const CLOSE_SETTLE: Duration = Duration::from_millis(350);
/// Wait-time threshold where the held timer turns amber.
pub const WAIT_WARNING_MS: i64 = 30_000;
/// Wait-time threshold where the held timer turns red.
pub const WAIT_CRITICAL_MS: i64 = 60_000;
/// Request context pane: starts at 45% of the editor area, so request and response split
/// about 45:55 and the editable response pane stays the larger one.
const REQUEST_PANE_DEFAULT_FRACTION: f32 = 0.45;
const REQUEST_PANE_MIN: f32 = 220.0;
const REQUEST_PANE_MAX_FRACTION: f32 = 0.55;

/// Visual urgency tier for how long a breakpoint gate has been held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUrgency {
    Calm,
    Warning,
    Critical,
}

/// Classify a held duration into calm (`< 30s`), warning (`30s..60s`), or critical (`>= 60s`).
pub fn wait_urgency(elapsed_ms: i64) -> WaitUrgency {
    if elapsed_ms >= WAIT_CRITICAL_MS {
        WaitUrgency::Critical
    } else if elapsed_ms >= WAIT_WARNING_MS {
        WaitUrgency::Warning
    } else {
        WaitUrgency::Calm
    }
}

/// Initial request pane width for a window `viewport_width` wide, within the drag limits.
pub fn request_pane_default(viewport_width: f32) -> f32 {
    ((viewport_width - metrics::PAUSED_LIST_WIDTH) * REQUEST_PANE_DEFAULT_FRACTION)
        .clamp(REQUEST_PANE_MIN, request_pane_max(viewport_width))
}

/// Widest the request pane may grow: 55% of the editor area (the window minus the rail).
pub fn request_pane_max(viewport_width: f32) -> f32 {
    ((viewport_width - metrics::PAUSED_LIST_WIDTH) * REQUEST_PANE_MAX_FRACTION)
        .max(REQUEST_PANE_MIN)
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

/// Bulk operation over queued live gates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkAction {
    ContinueUnmodified,
    DropAll,
}

/// Live progress and outcome counters for a sequential bulk run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkProgress {
    pub action: BulkAction,
    pub current: usize,
    pub total: usize,
    pub succeeded: usize,
    pub disappeared: usize,
    pub failed: usize,
    pub last_error: Option<String>,
}

impl BulkProgress {
    /// Progress text shown in the window while running, e.g. `"Continuing 3 of 10…"`.
    pub fn label(&self) -> String {
        let verb = match self.action {
            BulkAction::ContinueUnmodified => "Continuing",
            BulkAction::DropAll => "Dropping",
        };
        format!("{verb} {} of {}", self.current, self.total)
    }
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
        self.notice.clear();
        Ok(Some((token, resolution)))
    }

    /// True if `token` is currently live and not resolved here.
    pub fn is_live(&self, token: &str) -> bool {
        self.live_gates().iter().any(|gate| gate.token == token)
    }

    /// True if `token` is a live gate with local draft modifications.
    pub fn is_gate_dirty(&self, token: &str) -> bool {
        self.live_gates()
            .into_iter()
            .find(|gate| gate.token == token)
            .is_some_and(|gate| {
                self.drafts
                    .get(&gate.token)
                    .is_some_and(|draft| draft.is_dirty(gate))
            })
    }

    /// Number of live gates holding unsent local draft edits.
    pub fn edited_live_count(&self) -> usize {
        self.live_gates()
            .into_iter()
            .filter(|gate| self.is_gate_dirty(&gate.token))
            .count()
    }

    /// Tokens eligible for `action`, ordered oldest first.
    pub fn bulk_tokens(&self, action: BulkAction) -> Vec<String> {
        self.live_gates()
            .into_iter()
            .filter(|gate| match action {
                BulkAction::DropAll => true,
                BulkAction::ContinueUnmodified => !self
                    .drafts
                    .get(&gate.token)
                    .is_some_and(|draft| draft.is_dirty(gate)),
            })
            .map(|gate| gate.token.clone())
            .collect()
    }

    /// Resolution payload used for each gate in a bulk run.
    pub fn bulk_resolution(action: BulkAction) -> GateResolution {
        match action {
            BulkAction::ContinueUnmodified => GateResolution::Continue {
                value: None,
                decoded: None,
                mcp: false,
                approval: None,
            },
            BulkAction::DropAll => GateResolution::Drop,
        }
    }

    /// Apply one sequential bridge outcome to `progress` and model state.
    /// Returns `false` if the run should stop early (e.g. engine unavailable).
    pub fn record_bulk_step(
        &mut self,
        token: &str,
        result: BridgeResult<()>,
        progress: &mut BulkProgress,
    ) -> bool {
        match result {
            Ok(()) => {
                self.lost.retain(|entry| entry.gate.token != token);
                self.resolved.insert(token.to_string());
                progress.succeeded += 1;
                self.reselect();
                true
            }
            Err(BridgeError::Conflict(_)) | Err(BridgeError::NotFound(_)) => {
                progress.disappeared += 1;
                self.reselect();
                true
            }
            Err(error) => {
                progress.failed += 1;
                let fatal = matches!(error, BridgeError::Unavailable(_));
                progress.last_error = Some(error.to_string());
                !fatal
            }
        }
    }

    /// Finalize a bulk run and populate `notice` / `error`.
    pub fn finish_bulk(&mut self, progress: &BulkProgress, edited_kept: usize) {
        self.busy = false;
        let noun = |count: usize, singular: &str, plural: &str| -> String {
            if count == 1 {
                format!("1 {singular}")
            } else {
                format!("{count} {plural}")
            }
        };
        let (verb, singular, plural) = match progress.action {
            BulkAction::ContinueUnmodified => ("Continued", "gate", "gates"),
            BulkAction::DropAll => ("Dropped", "connection", "connections"),
        };

        if progress.failed > 0 {
            let err_detail = progress
                .last_error
                .as_deref()
                .unwrap_or("Gate resolution failed");
            if progress.succeeded == 0 && progress.disappeared == 0 {
                self.error = if progress.failed == 1 {
                    err_detail.to_string()
                } else {
                    format!("{} gates failed: {err_detail}", progress.failed)
                };
            } else {
                let mut parts = Vec::new();
                if progress.succeeded > 0 {
                    parts.push(format!(
                        "{verb} {}",
                        noun(progress.succeeded, singular, plural)
                    ));
                }
                if progress.disappeared > 0 {
                    parts.push(format!("{} already closed", progress.disappeared));
                }
                parts.push(format!("{} failed: {err_detail}", progress.failed));
                self.error = parts.join("; ");
            }
            self.notice.clear();
            return;
        }

        self.error.clear();
        if progress.succeeded == 0 && progress.disappeared > 0 {
            self.notice = if progress.disappeared == 1 {
                "The queued gate had already closed.".into()
            } else {
                format!(
                    "All {} queued gates had already closed.",
                    progress.disappeared
                )
            };
            return;
        }

        let mut detail = Vec::new();
        if progress.disappeared > 0 {
            detail.push(format!("{} already closed", progress.disappeared));
        }
        if edited_kept > 0 {
            detail.push(format!("{edited_kept} edited kept"));
        }
        let main = format!("{verb} {}", noun(progress.succeeded, singular, plural));
        self.notice = if detail.is_empty() {
            format!("{main}.")
        } else {
            format!("{main} ({}).", detail.join(", "))
        };
    }

    /// Synchronously execute a bulk action through `bridge` (used by unit tests).
    pub fn resolve_bulk(
        &mut self,
        bridge: &dyn UiBackendBridge,
        action: BulkAction,
    ) -> BulkProgress {
        let tokens = self.bulk_tokens(action);
        let mut progress = BulkProgress {
            action,
            current: 0,
            total: tokens.len(),
            succeeded: 0,
            disappeared: 0,
            failed: 0,
            last_error: None,
        };
        if tokens.is_empty() || self.busy {
            return progress;
        }
        self.busy = true;
        self.error.clear();
        self.notice.clear();
        for (idx, token) in tokens.iter().enumerate() {
            progress.current = idx + 1;
            if !self.is_live(token) {
                progress.disappeared += 1;
                continue;
            }
            let result = bridge.resolve_gate(token.clone(), Self::bulk_resolution(action));
            if !self.record_bulk_step(token, result, &mut progress) {
                break;
            }
        }
        let edited_kept = if action == BulkAction::ContinueUnmodified {
            self.edited_live_count()
        } else {
            0
        };
        self.finish_bulk(&progress, edited_kept);
        progress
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HeaderEditMode {
    #[default]
    Table,
    Json,
}

struct HeaderRowInputs {
    id: u64,
    name: Entity<InputState>,
    value: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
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
    header_modes: HashMap<String, HeaderEditMode>,
    header_rows: Vec<HeaderRowInputs>,
    next_header_row_id: u64,
    header_switch_error: Option<String>,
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
    pending_action: Option<GateAction>,
    bulk_progress: Option<BulkProgress>,
    confirm_drop_all: bool,
    confirm_drop_all_closing: bool,
    _confirm_close: Option<Task<()>>,
    copied_target: Option<SharedString>,
    _copy_reset: Option<Task<()>>,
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
                let keep_going = this.update(cx, |this, cx| {
                    if !this.model.live_gates().is_empty() {
                        cx.notify();
                    }
                });
                if keep_going.is_err() {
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
            header_modes: HashMap::new(),
            header_rows: Vec::new(),
            next_header_row_id: 0,
            header_switch_error: None,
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
            pending_action: None,
            bulk_progress: None,
            confirm_drop_all: false,
            confirm_drop_all_closing: false,
            _confirm_close: None,
            copied_target: None,
            _copy_reset: None,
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
        self.header_modes
            .retain(|token, _| self.model.entry(token).is_some());
        if self.model.live_gates().is_empty() {
            self.confirm_drop_all = false;
            self.confirm_drop_all_closing = false;
            self._confirm_close = None;
        }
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
        self.header_switch_error = None;
        self.expanded_events.clear();
        let draft = self
            .model
            .selected
            .as_deref()
            .and_then(|token| self.model.draft(token))
            .unwrap_or_default();
        match parse_header_pairs(&draft.headers) {
            Ok(pairs) => {
                self.rebuild_header_rows(&pairs, window, cx);
            }
            Err(_) => {
                self.header_rows.clear();
                if let Some(token) = &self.loaded_token {
                    self.header_modes
                        .insert(token.clone(), HeaderEditMode::Json);
                }
            }
        }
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
        let mut clear_header_error = false;
        let changed = self.model.update_draft(&token, |draft| {
            let slot = match field {
                DraftField::Url => &mut draft.url,
                DraftField::Method => &mut draft.method,
                DraftField::Status => &mut draft.status,
                DraftField::Event => &mut draft.event,
                DraftField::EventId => &mut draft.event_id,
                DraftField::Retry => &mut draft.retry,
                DraftField::Headers => {
                    if parse_header_pairs(&value).is_ok() {
                        clear_header_error = true;
                    }
                    &mut draft.headers
                }
                DraftField::Body => &mut draft.body,
                DraftField::Decoded => &mut draft.decoded_text,
            };
            if *slot != value {
                *slot = value;
            }
        });
        if clear_header_error && self.header_switch_error.is_some() {
            self.header_switch_error = None;
            cx.notify();
        }
        if changed {
            cx.notify();
        }
    }

    fn current_header_mode(&self, token: &str, draft: &GateDraft) -> HeaderEditMode {
        if parse_header_pairs(&draft.headers).is_err() {
            return HeaderEditMode::Json;
        }
        self.header_modes
            .get(token)
            .copied()
            .unwrap_or(HeaderEditMode::Table)
    }

    fn make_header_row(
        &mut self,
        name: String,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> HeaderRowInputs {
        let id = self.next_header_row_id;
        self.next_header_row_id += 1;
        let name_state = cx.new(|cx| InputState::new(window, cx).placeholder("Name"));
        if !name.is_empty() {
            name_state.update(cx, |input, cx| input.set_value(name, window, cx));
        }
        let value_state = cx.new(|cx| InputState::new(window, cx).placeholder("Value"));
        if !value.is_empty() {
            value_state.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        let sub_name = cx.subscribe_in(
            &name_state,
            window,
            |this, _state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_header_table_change(window, cx);
                }
            },
        );
        let sub_value = cx.subscribe_in(
            &value_state,
            window,
            |this, _state, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_header_table_change(window, cx);
                }
            },
        );
        HeaderRowInputs {
            id,
            name: name_state,
            value: value_state,
            _subscriptions: vec![sub_name, sub_value],
        }
    }

    fn rebuild_header_rows(
        &mut self,
        pairs: &[(String, String)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.header_rows.clear();
        for (name, value) in pairs {
            let row = self.make_header_row(name.clone(), value.clone(), window, cx);
            self.header_rows.push(row);
        }
    }

    fn collect_header_rows(&self, cx: &Context<Self>) -> Vec<(String, String)> {
        self.header_rows
            .iter()
            .map(|row| {
                (
                    row.name.read(cx).value().to_string(),
                    row.value.read(cx).value().to_string(),
                )
            })
            .collect()
    }

    fn commit_header_pairs(
        &mut self,
        token: &str,
        pairs: &[(String, String)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let serialized = serialize_header_pairs(pairs);
        let updated = self.model.update_draft(token, |draft| {
            draft.headers = serialized.clone();
        });
        if updated {
            self.header_switch_error = None;
            self.headers
                .update(cx, |editor, cx| editor.set_value(serialized, window, cx));
            cx.notify();
        }
    }

    fn on_header_table_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(token) = self
            .loaded_token
            .clone()
            .filter(|token| self.model.selected.as_ref() == Some(token))
        else {
            return;
        };
        let Some(draft) = self.model.draft(&token) else {
            return;
        };
        if self.current_header_mode(&token, &draft) != HeaderEditMode::Table {
            return;
        }
        let pairs = self.collect_header_rows(cx);
        if header_pairs_equal_json(&draft.headers, &pairs) {
            return;
        }
        self.commit_header_pairs(&token, &pairs, window, cx);
    }

    fn add_header_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.busy {
            return;
        }
        let Some(token) = self.model.selected.clone() else {
            return;
        };
        if self
            .model
            .entry(&token)
            .is_none_or(|entry| entry.ended.is_some())
        {
            return;
        }
        let row = self.make_header_row(String::new(), String::new(), window, cx);
        let name_input = row.name.clone();
        self.header_rows.push(row);
        name_input.update(cx, |input, cx| input.focus(window, cx));
        let pairs = self.collect_header_rows(cx);
        self.commit_header_pairs(&token, &pairs, window, cx);
    }

    fn remove_header_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.busy || index >= self.header_rows.len() {
            return;
        }
        let Some(token) = self.model.selected.clone() else {
            return;
        };
        if self
            .model
            .entry(&token)
            .is_none_or(|entry| entry.ended.is_some())
        {
            return;
        }
        self.header_rows.remove(index);
        let pairs = self.collect_header_rows(cx);
        self.commit_header_pairs(&token, &pairs, window, cx);
    }

    fn set_header_mode(
        &mut self,
        mode: HeaderEditMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(token) = self.model.selected.clone() else {
            return;
        };
        let Some(draft) = self.model.draft(&token) else {
            return;
        };
        match mode {
            HeaderEditMode::Table => match parse_header_pairs(&draft.headers) {
                Ok(pairs) => {
                    self.header_switch_error = None;
                    self.rebuild_header_rows(&pairs, window, cx);
                    self.header_modes.insert(token, HeaderEditMode::Table);
                }
                Err(error) => {
                    // Invalid JSON blocks switching to Table and surfaces the error inline.
                    self.header_modes.insert(token, HeaderEditMode::Json);
                    self.header_switch_error = Some(error);
                }
            },
            HeaderEditMode::Json => {
                self.header_switch_error = None;
                if self.headers.read(cx).value().as_ref() != draft.headers {
                    let text = draft.headers.clone();
                    self.headers
                        .update(cx, |editor, cx| editor.set_value(text, window, cx));
                }
                self.header_modes.insert(token, HeaderEditMode::Json);
            }
        }
        cx.notify();
    }

    fn run_bulk(&mut self, action: BulkAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.busy {
            return;
        }
        let tokens = self.model.bulk_tokens(action);
        if tokens.is_empty() {
            self.confirm_drop_all = false;
            self.confirm_drop_all_closing = false;
            self._confirm_close = None;
            cx.notify();
            return;
        }
        self.confirm_drop_all = false;
        self.confirm_drop_all_closing = false;
        self._confirm_close = None;
        self.model.busy = true;
        self.model.error.clear();
        self.model.notice.clear();
        self.pending_action = None;
        let total = tokens.len();
        self.bulk_progress = Some(BulkProgress {
            action,
            current: 1,
            total,
            succeeded: 0,
            disappeared: 0,
            failed: 0,
            last_error: None,
        });
        let bridge = self.bridge.clone();
        cx.spawn_in(window, async move |this, cx| {
            for (idx, token) in tokens.into_iter().enumerate() {
                let step_num = idx + 1;
                let should_send = this.update(cx, |this, cx| {
                    if let Some(progress) = &mut this.bulk_progress {
                        progress.current = step_num;
                    }
                    if !this.model.is_live(&token) {
                        if let Some(progress) = &mut this.bulk_progress {
                            progress.disappeared += 1;
                        }
                        cx.notify();
                        false
                    } else if action == BulkAction::ContinueUnmodified
                        && this.model.is_gate_dirty(&token)
                    {
                        // Edited while the run was in progress: keep it paused with its draft.
                        cx.notify();
                        false
                    } else {
                        cx.notify();
                        true
                    }
                });
                let Ok(should_send) = should_send else {
                    return;
                };
                if !should_send {
                    continue;
                }
                let bridge_ref = bridge.clone();
                let resolve_token = token.clone();
                let resolution = PausedModel::bulk_resolution(action);
                let result = cx
                    .background_executor()
                    .spawn(async move { bridge_ref.resolve_gate(resolve_token, resolution) })
                    .await;
                let keep_going = this.update(cx, |this, cx| {
                    let Some(mut progress) = this.bulk_progress.take() else {
                        return false;
                    };
                    let cont = this.model.record_bulk_step(&token, result, &mut progress);
                    this.bulk_progress = Some(progress);
                    cx.notify();
                    cont
                });
                match keep_going {
                    Ok(true) => {}
                    Ok(false) | Err(_) => break,
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(progress) = this.bulk_progress.take() {
                    let edited_kept = if action == BulkAction::ContinueUnmodified {
                        this.model.edited_live_count()
                    } else {
                        0
                    };
                    this.model.finish_bulk(&progress, edited_kept);
                } else {
                    this.model.busy = false;
                }
                this.after_change(window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn resolve(&mut self, action: GateAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.confirm_drop_all {
            // The modal confirmation owns input; keyboard-reachable buttons beneath it stay inert.
            return;
        }
        let Ok(Some((token, resolution))) = self.model.begin_resolution(action) else {
            cx.notify();
            return;
        };
        self.pending_action = Some(action);
        let bridge = self.bridge.clone();
        let resolve_token = token.clone();
        let task = cx
            .background_executor()
            .spawn(async move { bridge.resolve_gate(resolve_token, resolution) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.pending_action = None;
                let _ = this.model.finish_resolution(token, action, result);
                this.after_change(window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn dismiss_confirm_drop_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.confirm_drop_all || self.confirm_drop_all_closing {
            return;
        }
        if cx.reduce_motion() {
            self.confirm_drop_all = false;
            self.confirm_drop_all_closing = false;
            self._confirm_close = None;
            cx.notify();
            return;
        }
        self.confirm_drop_all_closing = true;
        self._confirm_close = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(theme_motion::EXIT_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.confirm_drop_all = false;
                this.confirm_drop_all_closing = false;
                this._confirm_close = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn copy_text(
        &mut self,
        target: impl Into<SharedString>,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target: SharedString = target.into();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_target = Some(target.clone());
        self._copy_reset = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.copied_target.as_ref() == Some(&target) {
                    this.copied_target = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn is_copied(&self, target: &str) -> bool {
        self.copied_target.as_deref() == Some(target)
    }

    fn select_relative(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let tokens: Vec<String> = self
            .model
            .entries()
            .into_iter()
            .map(|e| e.gate.token.clone())
            .collect();
        if tokens.is_empty() {
            return;
        }
        let next = match self
            .model
            .selected
            .as_deref()
            .and_then(|sel| tokens.iter().position(|t| t == sel))
        {
            Some(index) => {
                let target = (index as isize + delta).clamp(0, tokens.len() as isize - 1) as usize;
                tokens[target].clone()
            }
            None => tokens[0].clone(),
        };
        if self.model.selected.as_deref() != Some(next.as_str()) {
            self.select_gate(&next, window, cx);
        }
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
        if self.bulk_progress.is_some() || !self.model.auto_close_candidate() {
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

    fn render_rail(
        &self,
        stacked: bool,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = now_ms();
        let mono = mono_font(cx);
        let entries = self.model.entries();
        let count = entries.len();
        let rows: Vec<AnyElement> = entries
            .into_iter()
            .map(|GateEntry { gate, ended }| {
                let token = gate.token.clone();
                let dirty_token = token.clone();
                let selected = self.model.selected.as_deref() == Some(gate.token.as_str());
                let dirty = ended.is_none()
                    && self
                        .model
                        .drafts
                        .get(&gate.token)
                        .is_some_and(|d| d.is_dirty(gate));
                let (host, path) = split_url(&gate_url(gate));
                let device = self.model.devices.get(&gate.record_id).cloned();
                let method = gate_method(gate);
                let stage_kind = stage_of(&gate.stage);
                let stage_color: Hsla = palette.stage_color(stage_kind).into();
                let method_color: Hsla = if selected {
                    method_color_selected(palette, &method).into()
                } else {
                    palette.method_color(&method).into()
                };
                let primary_text: Hsla = if selected {
                    palette.selection_text.into()
                } else {
                    palette.text.into()
                };
                let secondary_text: Hsla = if selected {
                    palette.selection_muted.into()
                } else {
                    palette.muted.into()
                };
                let title = [
                    Some(format!("{host}{path}")),
                    device.clone(),
                    ended.map(|e| format!("Disconnected: {}", e.reason)),
                ]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
                let wait: AnyElement = match ended {
                    Some(_) => {
                        let warn_color = if selected {
                            Hsla::from(palette.q_warn.mix(palette.panel, 82.0))
                        } else {
                            Hsla::from(palette.q_warn)
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .text_color(warn_color)
                            .when(selected, |d| {
                                d.px(px(space::XS))
                                    .rounded(px(radii::PILL))
                                    .bg(Hsla::from(palette.panel))
                            })
                            .child(
                                Icon::new(IconName::Unplug)
                                    .size(px(metrics::ICON_SM))
                                    .text_color(warn_color),
                            )
                            .child("Disconnected")
                            .into_any_element()
                    }
                    None => {
                        let elapsed = now - gate.paused_at.unwrap_or(now);
                        let urgency = wait_urgency(elapsed);
                        let label = format_wait(elapsed);
                        match urgency {
                            WaitUrgency::Calm => div()
                                .font_family(mono.clone())
                                .text_color(secondary_text)
                                .child(label)
                                .into_any_element(),
                            WaitUrgency::Warning | WaitUrgency::Critical => {
                                let tone = if urgency == WaitUrgency::Critical {
                                    palette.danger
                                } else {
                                    palette.q_warn
                                };
                                div()
                                    .font_family(mono.clone())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(Hsla::from(tone))
                                    .when(selected, |d| {
                                        d.px(px(space::XS))
                                            .rounded(px(radii::PILL))
                                            .bg(Hsla::from(tone.mix(palette.panel, 12.0)))
                                    })
                                    .child(label)
                                    .into_any_element()
                            }
                        }
                    }
                };
                let subtitle = if !host.is_empty() {
                    host
                } else {
                    device.unwrap_or_default()
                };
                let accent_bar = selected.then(|| {
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.0))
                        .bg(if ended.is_some() {
                            Hsla::from(palette.q_warn)
                        } else {
                            stage_color
                        })
                        .into_any_element()
                });
                div()
                    .id(SharedString::from(format!("paused-item-{token}")))
                    .relative()
                    .flex()
                    .flex_none()
                    .flex_col()
                    .gap(px(space::XS))
                    .px(px(space::LG))
                    .py(px(space::SM))
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(Hsla::from(palette.line_subtle))
                    .text_color(primary_text)
                    .when(selected, |row| {
                        row.bg(Hsla::from(palette.selection))
                            .hover(|style| style.bg(Hsla::from(palette.selection_hover)))
                    })
                    .when(!selected, |row| {
                        row.hover(|style| style.bg(Hsla::from(palette.hover)))
                    })
                    .when(ended.is_some(), |row| row.opacity(0.8))
                    .tooltip_text(title)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.select_gate(&token, window, cx)
                    }))
                    .children(accent_bar)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .min_w_0()
                            .child(
                                div()
                                    .flex_none()
                                    .font_family(mono.clone())
                                    .text_size(px(typography::CELL_METHOD))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(method_color)
                                    .child(method),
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
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(typography::CELL_TIME))
                                    .child(wait),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .min_w_0()
                            .child(if selected {
                                stage_badge_selected(&gate.stage, false, palette)
                            } else {
                                stage_badge(&gate.stage, false, palette)
                            })
                            .when(!subtitle.is_empty(), |row| {
                                row.child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(typography::CELL_HOST))
                                        .text_color(secondary_text)
                                        .child(subtitle),
                                )
                            })
                            .when(dirty, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "paused-dirty-{dirty_token}"
                                        )))
                                        .ml_auto()
                                        .flex_none()
                                        .size(px(6.0))
                                        .rounded(px(radii::PILL))
                                        .bg(Hsla::from(palette.q_warn))
                                        .aria_label("Has unsaved local edits")
                                        .tooltip_text("Has unsaved local edits"),
                                )
                            }),
                    )
                    .into_any_element()
            })
            .collect();

        let rail_header = div()
            .h(px(metrics::COLUMN_HEADING_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .px(px(space::LG))
            .bg(Hsla::from(palette.panel))
            .border_b_1()
            .border_color(Hsla::from(palette.line))
            .text_size(px(typography::COLUMN_HEADING))
            .font_weight(FontWeight::MEDIUM)
            .text_color(Hsla::from(palette.text_secondary))
            .child("Queue")
            .child(
                div()
                    .text_size(px(typography::CELL_TIME))
                    .text_color(Hsla::from(palette.muted))
                    .child(if count == 0 {
                        "Empty".to_string()
                    } else {
                        "Oldest first".to_string()
                    }),
            );

        let live_count = self.model.live_gates().len();
        let show_bulk_bar = live_count > 0 || self.bulk_progress.is_some();
        let unmodified_count = self.model.bulk_tokens(BulkAction::ContinueUnmodified).len();
        let edited_count = live_count.saturating_sub(unmodified_count);
        let continue_all_label: String = match &self.bulk_progress {
            Some(progress) if progress.action == BulkAction::ContinueUnmodified => progress.label(),
            _ => "Continue unmodified".to_string(),
        };
        let drop_all_label: String = match &self.bulk_progress {
            Some(progress) if progress.action == BulkAction::DropAll => progress.label(),
            _ => "Drop all".to_string(),
        };
        let continue_tooltip = if unmodified_count == 0 {
            "All queued gates have unsaved local edits".to_string()
        } else if edited_count > 0 {
            format!("Continue {unmodified_count} unmodified unchanged; keep {edited_count} edited")
        } else {
            format!("Continue all {unmodified_count} unmodified gates unchanged")
        };

        div()
            .id("paused-list")
            .flex_none()
            .flex()
            .flex_col()
            .bg(Hsla::from(palette.sidebar))
            .border_color(Hsla::from(palette.line))
            .when(!stacked, |d| {
                d.w(px(metrics::PAUSED_LIST_WIDTH)).h_full().border_r_1()
            })
            .when(stacked, |d| {
                d.w_full()
                    .min_h(px(96.0))
                    .max_h(relative(0.28))
                    .border_b_1()
            })
            .child(rail_header)
            .child(
                div()
                    .id("paused-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows)
                    .when(count == 0, |d| {
                        d.child(
                            div()
                                .p(px(space::XL))
                                .text_center()
                                .text_size(px(typography::H3))
                                .text_color(Hsla::from(palette.muted))
                                .child("Nothing paused"),
                        )
                    }),
            )
            .when(show_bulk_bar, |rail| {
                let can_continue_all = !self.model.busy && unmodified_count > 0;
                let can_drop_all = !self.model.busy && live_count > 0;
                rail.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(space::MD))
                        .px(px(space::MD))
                        .py(px(space::SM))
                        .border_t_1()
                        .border_color(Hsla::from(palette.line))
                        .bg(Hsla::from(palette.panel))
                        .child(
                            Button::new("continue-all-unmodified")
                                .label(continue_all_label)
                                .icon(Icon::new(IconName::Play))
                                .small()
                                .outline()
                                .tooltip(continue_tooltip)
                                .disabled(!can_continue_all)
                                .when(can_continue_all, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.run_bulk(BulkAction::ContinueUnmodified, window, cx)
                                })),
                        )
                        .child(
                            Button::new("drop-all-gates")
                                .label(drop_all_label)
                                .icon(Icon::new(IconName::Unplug))
                                .small()
                                .danger()
                                .outline()
                                .tooltip(format!("Drop all {live_count} queued connections"))
                                .disabled(!can_drop_all)
                                .when(can_drop_all, |b| b.cursor_pointer())
                                .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                    if !this.model.busy && !this.model.live_gates().is_empty() {
                                        this.confirm_drop_all = true;
                                        this.confirm_drop_all_closing = false;
                                        this._confirm_close = None;
                                        cx.notify();
                                    }
                                })),
                        ),
                )
            })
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
        let lock = div()
            .flex()
            .items_center()
            .gap(px(space::XS))
            .child(Icon::new(IconName::Lock).size(px(11.0)).text_color(muted))
            .child("Read-only");
        let copied = self.is_copied("request-body");
        let body: AnyElement = match self.model.contexts.get(token) {
            None => div().text_color(muted).child("Loading").into_any_element(),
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
                    .gap(px(space::MD))
                    .child(div().flex_none().child(disclosure_header(
                        "request-headers",
                        format!("Headers ({})", request.headers.len()),
                        open,
                        palette,
                        cx.listener(|this, _: &ClickEvent, _w, cx| {
                            this.show_request_headers = !this.show_request_headers;
                            cx.notify();
                        }),
                    )))
                    .when(open, |pane| {
                        pane.child(
                            div()
                                .id("request-headers-list")
                                .flex_none()
                                .max_h(px(180.0))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .gap(px(space::XS))
                                .p(px(space::MD))
                                .rounded(px(radii::INPUT))
                                .border_1()
                                .border_color(Hsla::from(palette.line_subtle))
                                .bg(Hsla::from(palette.input))
                                .when(request.headers.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .text_size(px(typography::H3))
                                            .text_color(muted)
                                            .child("No headers"),
                                    )
                                })
                                .children(request.headers.iter().map(|(name, value)| {
                                    div()
                                        .flex()
                                        .gap(px(space::MD))
                                        .font_family(mono.clone())
                                        .text_size(px(typography::H3))
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(muted)
                                                .child(format!("{name}:")),
                                        )
                                        .child(div().flex_1().min_w_0().child(value.clone()))
                                })),
                        )
                    })
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(typography::H3))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(Hsla::from(palette.text_secondary))
                                    .child("Body"),
                            )
                            .child(
                                Button::new("copy-request-body")
                                    .label(if copied { "Copied" } else { "Copy" })
                                    .icon(Icon::new(if copied {
                                        IconName::Check
                                    } else {
                                        IconName::Copy
                                    }))
                                    .small()
                                    .ghost()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        let text = this.request_body.read(cx).value().to_string();
                                        this.copy_text("request-body", text, window, cx);
                                    })),
                            ),
                    )
                    .child(
                        div().flex_1().min_h(px(100.0)).child(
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
                    .into_any_element()
            }
        };
        div()
            .id("editor-request-pane")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .p(px(space::XL))
            .bg(Hsla::from(palette.panel))
            .child(section_heading("Request", lock, palette))
            .child(body)
            .into_any_element()
    }

    fn render_event_history(
        &self,
        token: &str,
        palette: &StreamglassPalette,
        window: &mut Window,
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
        let list: AnyElement = match context {
            None => div().text_color(muted).child("Loading").into_any_element(),
            Some(Err(message)) => div()
                .text_color(muted)
                .child(message.clone())
                .into_any_element(),
            Some(Ok(context)) if context.events.is_empty() => {
                div().text_color(muted).child("None").into_any_element()
            }
            Some(Ok(context)) => div()
                .id("sse-history-list")
                .max_h(px(180.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(space::XXS))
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
                    let copy_key = format!("sse-event-{index}");
                    let copied = self.is_copied(&copy_key);
                    let raw_data = event.data.clone().unwrap_or_default();
                    let chevron = motion::rotating_chevron(
                        format!("sse-history-chevron-{index}"),
                        open,
                        metrics::ICON_SM,
                        palette.muted,
                        window,
                        cx,
                    );
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(space::XS))
                        .child(
                            div()
                                .id(SharedString::from(format!("sse-history-{index}")))
                                .flex()
                                .items_center()
                                .gap(px(space::MD))
                                .min_w_0()
                                .px(px(space::SM))
                                .h(px(metrics::ROW_HEIGHT_DENSE))
                                .rounded(px(radii::BADGE))
                                .cursor_pointer()
                                .hover(|style| style.bg(Hsla::from(palette.hover)))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                    if !this.expanded_events.remove(&index) {
                                        this.expanded_events.insert(index);
                                    }
                                    cx.notify();
                                }))
                                .child(chevron)
                                .child(
                                    div()
                                        .flex_none()
                                        .font_family(mono.clone())
                                        .text_color(muted)
                                        .child(format!("{number:03}")),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(
                                            event.event.clone().unwrap_or_else(|| "message".into()),
                                        ),
                                )
                                .when_some(event.id.clone(), |row, id| {
                                    row.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(muted)
                                            .child(format!("ID {id}")),
                                    )
                                })
                                .child(
                                    div()
                                        .ml_auto()
                                        .flex_none()
                                        .font_family(mono.clone())
                                        .text_color(muted)
                                        .text_size(px(typography::CELL_TIME))
                                        .child(time),
                                ),
                        )
                        .when(open, |item| {
                            let copy_text_val = raw_data.clone();
                            item.child(
                                div()
                                    .relative()
                                    .child(code_block(
                                        prepare_json(&raw_data).text,
                                        mono.clone(),
                                        palette,
                                    ))
                                    .child(
                                        div()
                                            .absolute()
                                            .top(px(space::XS))
                                            .right(px(space::XS))
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "copy-sse-event-{index}"
                                                )))
                                                .label(if copied { "Copied" } else { "Copy" })
                                                .icon(Icon::new(if copied {
                                                    IconName::Check
                                                } else {
                                                    IconName::Copy
                                                }))
                                                .small()
                                                .ghost()
                                                .cursor_pointer()
                                                .on_click(cx.listener(
                                                    move |this, _: &ClickEvent, window, cx| {
                                                        this.copy_text(
                                                            copy_key.clone(),
                                                            copy_text_val.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            ),
                                    ),
                            )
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
            .gap(px(space::MD))
            .pb(px(space::LG))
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
        let stage_kind = stage_of(stage);
        let stage_color = Hsla::from(palette.stage_color(stage_kind));
        let unavailable = body_unavailable(gate);
        let now = now_ms();
        let method = gate_method(gate);
        let device = self.model.devices.get(&gate.record_id).cloned();
        let display_url = {
            let url = gate_url(gate);
            if url.is_empty() {
                draft.url.clone()
            } else {
                url
            }
        };
        let url_copied = self.is_copied("context-url");

        let held: AnyElement = match ended {
            Some(_) => pill(
                IconName::Unplug,
                "Disconnected".into(),
                palette.q_warn.into(),
            )
            .into_any_element(),
            None => {
                let elapsed = now - gate.paused_at.unwrap_or(now);
                let urgency = wait_urgency(elapsed);
                let tone = match urgency {
                    WaitUrgency::Calm => palette.accent,
                    WaitUrgency::Warning => palette.q_warn,
                    WaitUrgency::Critical => palette.danger,
                };
                let badge = pill(
                    IconName::Pause,
                    format!("Held · {}", format_wait(elapsed)).into(),
                    tone.into(),
                );
                if urgency == WaitUrgency::Calm {
                    badge.into_any_element()
                } else {
                    badge
                        .id("paused-held-pill")
                        .tooltip_text(if urgency == WaitUrgency::Critical {
                            "Held over 60s — clients often time out while paused"
                        } else {
                            "Held over 30s — continue soon to avoid client timeouts"
                        })
                        .into_any_element()
                }
            }
        };
        let make_copy_url_button = || {
            (!display_url.is_empty()).then(|| {
                let url_to_copy = display_url.clone();
                Button::new("copy-context-url")
                    .label(if url_copied { "Copied" } else { "Copy URL" })
                    .icon(Icon::new(if url_copied {
                        IconName::Check
                    } else {
                        IconName::Copy
                    }))
                    .small()
                    .ghost()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.copy_text("context-url", url_to_copy.clone(), window, cx);
                    }))
            })
        };
        let context_box = div()
            .flex()
            .overflow_hidden()
            .rounded(px(radii::CARD))
            .border_1()
            .border_color(Hsla::from(palette.line))
            .bg(Hsla::from(palette.panel))
            .child(div().w(px(3.0)).flex_none().bg(if ended.is_some() {
                Hsla::from(palette.q_warn)
            } else {
                stage_color
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(space::XS))
                    .px(px(space::LG))
                    .py(px(space::MD))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(space::MD))
                            .when(stage != "request", |row| {
                                row.child(
                                    div()
                                        .flex_none()
                                        .font_family(mono.clone())
                                        .text_size(px(typography::CELL_METHOD))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(Hsla::from(palette.method_color(&method)))
                                        .child(method),
                                )
                            })
                            .child(stage_badge(stage, false, palette))
                            .child(held)
                            .when_some(device, |row, device_name| {
                                row.child(
                                    div()
                                        .id("paused-device-pill")
                                        .flex()
                                        .items_center()
                                        .gap(px(space::XS))
                                        .min_w_0()
                                        .max_w(px(180.0))
                                        .overflow_hidden()
                                        .px(px(space::SM))
                                        .h(px(metrics::BADGE_HEIGHT))
                                        .rounded(px(radii::PILL))
                                        .bg(Hsla::from(palette.raised))
                                        .border_1()
                                        .border_color(Hsla::from(palette.line))
                                        .text_size(px(typography::BADGE))
                                        .text_color(Hsla::from(palette.text_secondary))
                                        .tooltip_text(device_name.clone())
                                        .child(
                                            Icon::new(IconName::Smartphone)
                                                .size(px(metrics::ICON_SM))
                                                .text_color(muted)
                                                .flex_none(),
                                        )
                                        .child(div().min_w_0().truncate().child(device_name)),
                                )
                            })
                            .child(
                                div()
                                    .ml_auto()
                                    .flex()
                                    .items_center()
                                    .gap(px(space::SM))
                                    .min_w_0()
                                    .when(stage == "request", |right| {
                                        right.children(make_copy_url_button())
                                    })
                                    .child(
                                        div()
                                            .id("paused-record-id")
                                            .font_family(mono.clone())
                                            .text_size(px(typography::H3))
                                            .text_color(muted)
                                            .truncate()
                                            .tooltip_text(format!("Flow ID: {}", gate.record_id))
                                            .child(gate.record_id.clone()),
                                    ),
                            ),
                    )
                    .when(stage != "request", |col| {
                        col.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(space::SM))
                                .min_w_0()
                                .child(
                                    div()
                                        .id("paused-context-url")
                                        .flex_1()
                                        .min_w_0()
                                        .font_family(mono.clone())
                                        .text_size(px(typography::H3))
                                        .text_color(Hsla::from(palette.text_secondary))
                                        .truncate()
                                        .tooltip_text(display_url.clone())
                                        .child(display_url.clone()),
                                )
                                .children(make_copy_url_button()),
                        )
                    }),
            );

        let ended_alert = ended.map(|ended| {
            let hint = if is_disconnect(&ended.reason) {
                " Usually the app’s or server’s own timeout: continue sooner, or raise the app timeout while debugging."
            } else {
                ""
            };
            div()
                .flex()
                .overflow_hidden()
                .rounded(px(radii::CARD))
                .border_1()
                .border_color(Hsla::from(palette.q_warn.mix(palette.line, 40.0)))
                .bg(Hsla::from(palette.q_warn.mix(palette.bg, 8.0)))
                .child(div().w(px(3.0)).flex_none().bg(Hsla::from(palette.q_warn)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .gap(px(space::MD))
                        .p(px(space::LG))
                        .child(
                            div().pt(px(1.0)).flex_none().child(
                                Icon::new(IconName::Unplug)
                                    .size(px(15.0))
                                    .text_color(Hsla::from(palette.q_warn)),
                            ),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(space::XS))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(format!(
                                    "Connection closed after {} paused. {}",
                                    format_wait(ended.paused_ms),
                                    ended_consequence(stage)
                                )))
                                .child(
                                    div()
                                        .text_color(Hsla::from(palette.text_secondary))
                                        .child(format!(
                                            "{}.{hint} Your edits are kept below, read-only, and were not sent.",
                                            ended.reason
                                        )),
                                ),
                        ),
                )
        });

        // The field column fills the pane so the body editor can take the remaining height.
        let mut fields = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(space::LG));
        match stage {
            "request" => {
                fields = fields.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_start()
                        .gap(px(space::MD))
                        .child(div().w(px(110.0)).flex_none().child(field(
                            "Method",
                            div().font_family(mono.clone()).child(bordered_input(
                                Input::new(&self.method).readonly(read_only),
                                palette,
                            )),
                            palette,
                        )))
                        .child(div().flex_1().min_w_0().child(field(
                            "URL",
                            div().font_family(mono.clone()).child(bordered_input(
                                Input::new(&self.url).readonly(read_only),
                                palette,
                            )),
                            palette,
                        ))),
                );
            }
            "response" => {
                let parsed_status = draft.status.trim().parse::<i64>().ok();
                let switching = parsed_status == Some(101)
                    && gate.value.get("statusCode").and_then(Value::as_i64) == Some(101);
                let status_valid =
                    parsed_status.is_some_and(|code| (200..=599).contains(&code) || switching);
                let status_badge = parsed_status
                    .filter(|_| status_valid)
                    .and_then(|code| u16::try_from(code).ok())
                    .map(|code| {
                        let tone = match code {
                            200..=299 => palette.q_ok,
                            300..=399 => palette.accent,
                            400..=499 => palette.q_warn,
                            500..=599 => palette.danger,
                            _ => palette.muted,
                        };
                        let label = match http_status_phrase(code) {
                            Some(phrase) => format!("{code} {phrase}"),
                            None => format!("{code}"),
                        };
                        crate::components::badge(label, tone, palette)
                    });
                fields = fields.child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(space::XS))
                        .child(field(
                            "Status code",
                            div()
                                .flex()
                                .items_center()
                                .gap(px(space::MD))
                                .child(div().w(px(120.0)).font_family(mono.clone()).child(
                                    bordered_input_invalid(
                                        Input::new(&self.status).readonly(read_only),
                                        !status_valid,
                                        palette,
                                    ),
                                ))
                                .children(status_badge),
                            palette,
                        ))
                        .when(!status_valid, |col| {
                            col.child(field_error(STATUS_ERROR, palette))
                        }),
                );
            }
            _ => {
                let retry_trimmed = draft.retry.trim();
                let retry_invalid =
                    !retry_trimmed.is_empty() && retry_trimmed.parse::<u64>().is_err();
                fields = fields
                    .child(
                        field(
                            "Event type",
                            div().font_family(mono.clone()).child(bordered_input(
                                Input::new(&self.event).readonly(read_only),
                                palette,
                            )),
                            palette,
                        )
                        .flex_none(),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_start()
                            .gap(px(space::MD))
                            .child(div().flex_1().min_w_0().child(field(
                                "ID",
                                div().font_family(mono.clone()).child(bordered_input(
                                    Input::new(&self.event_id).readonly(read_only),
                                    palette,
                                )),
                                palette,
                            )))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(space::XS))
                                    .child(field(
                                        "Retry",
                                        div().font_family(mono.clone()).child(
                                            bordered_input_invalid(
                                                Input::new(&self.retry).readonly(read_only),
                                                retry_invalid,
                                                palette,
                                            ),
                                        ),
                                        palette,
                                    ))
                                    .when(retry_invalid, |col| {
                                        col.child(field_error(RETRY_ERROR, palette))
                                    }),
                            ),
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
            let segment_group = segmented_frame(palette)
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
            let mut modes = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(space::MD))
                .child(segment_group);
            if let Some(decoded) = &draft.decoded {
                modes = modes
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
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .text_size(px(typography::H3))
                            .text_color(Hsla::from(palette.q_warn))
                            .when(!decoded.warning.is_empty(), |d| {
                                d.child(
                                    Icon::new(IconName::TriangleAlert)
                                        .size(px(metrics::ICON_SM))
                                        .text_color(Hsla::from(palette.q_warn))
                                        .flex_none(),
                                )
                            })
                            .child(div().min_w_0().child(format!(
                                "{}{}",
                                decoded.warning,
                                if decoded.body != draft.decoded_text {
                                    " · edited"
                                } else {
                                    ""
                                }
                            ))),
                    );
            }
            fields = fields.child(div().flex_none().child(modes));
        }

        // Headers appear above Body (HTTP wire order) and stay open/closed across gate switches.
        if stage != "event" {
            let open = self.show_headers;
            let parsed_headers = parse_header_pairs(&draft.headers);
            let headers_error = parsed_headers.as_ref().err().cloned();
            let display_count = parsed_headers
                .as_ref()
                .map_or_else(|_| header_count(gate), Vec::len);
            let header_mode = self.current_header_mode(&gate.token, draft);
            let table_mode = header_mode == HeaderEditMode::Table && headers_error.is_none();
            let switch_error = self.header_switch_error.clone();
            let table_disabled = headers_error.is_some();
            let table_tooltip = if table_disabled {
                "Fix invalid JSON before switching to Table"
            } else {
                "Edit headers as key/value rows"
            };
            fields = fields
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .child(disclosure_header(
                            "gate-headers",
                            format!("Headers ({display_count})"),
                            open,
                            palette,
                            cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.show_headers = !this.show_headers;
                                cx.notify();
                            }),
                        ))
                        .when(headers_error.is_some(), |row| {
                            row.child(crate::components::pill(
                                "Invalid JSON",
                                palette.danger,
                                palette,
                            ))
                        }),
                )
                .when(open, |col| {
                    let mode_bar = div()
                        .flex_none()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(space::MD))
                        .child(
                            segmented_frame(palette)
                                .child(
                                    mode_button("headers-table-mode", "Table", table_mode)
                                        .tooltip(table_tooltip)
                                        .disabled(table_disabled)
                                        .when(!table_disabled, |b| b.cursor_pointer())
                                        .on_click(cx.listener(
                                            |this, _: &ClickEvent, window, cx| {
                                                this.set_header_mode(
                                                    HeaderEditMode::Table,
                                                    window,
                                                    cx,
                                                )
                                            },
                                        )),
                                )
                                .child(
                                    mode_button("headers-json-mode", "JSON", !table_mode)
                                        .tooltip(
                                            "Edit headers as JSON [[\"Name\", \"value\"]] pairs",
                                        )
                                        .cursor_pointer()
                                        .on_click(cx.listener(
                                            |this, _: &ClickEvent, window, cx| {
                                                this.set_header_mode(
                                                    HeaderEditMode::Json,
                                                    window,
                                                    cx,
                                                )
                                            },
                                        )),
                                ),
                        )
                        .when(table_mode, |bar| {
                            bar.child(
                                Button::new("add-header-row")
                                    .label("Add header")
                                    .icon(Icon::new(IconName::Plus))
                                    .small()
                                    .ghost()
                                    .disabled(read_only)
                                    .when(!read_only, |b| b.cursor_pointer())
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.add_header_row(window, cx)
                                    })),
                            )
                        });

                    let body_view: AnyElement = if table_mode {
                        let rows_empty = self.header_rows.is_empty();
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .rounded(px(radii::INPUT))
                            .border_1()
                            .border_color(line_strong)
                            .bg(Hsla::from(palette.input))
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap(px(space::SM))
                                    .px(px(space::MD))
                                    .py(px(space::XS))
                                    .bg(Hsla::from(palette.panel))
                                    .border_b_1()
                                    .border_color(Hsla::from(palette.line))
                                    .text_size(px(typography::COLUMN_HEADING))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(Hsla::from(palette.text_secondary))
                                    .child(
                                        div()
                                            .w(relative(0.32))
                                            .min_w(px(110.0))
                                            .max_w(px(200.0))
                                            .flex_none()
                                            .child("Name"),
                                    )
                                    .child(div().flex_1().min_w_0().child("Value"))
                                    .child(div().w(px(28.0)).flex_none()),
                            )
                            .when(rows_empty, |table| {
                                table.child(
                                    div()
                                        .px(px(space::MD))
                                        .py(px(space::LG))
                                        .text_size(px(typography::H3))
                                        .text_color(muted)
                                        .child("No headers. Use \"Add header\" to insert one."),
                                )
                            })
                            .when(!rows_empty, |table| {
                                table.child(
                                    div().id("headers-table-rows").flex().flex_col().children(
                                        self.header_rows.iter().enumerate().map(|(idx, row)| {
                                            let row_id = row.id;
                                            div()
                                                .id(SharedString::from(format!(
                                                    "header-row-{row_id}"
                                                )))
                                                .flex()
                                                .items_center()
                                                .gap(px(space::SM))
                                                .px(px(space::SM))
                                                .py(px(space::XS))
                                                .when(idx > 0, |r| {
                                                    r.border_t_1().border_color(Hsla::from(
                                                        palette.line_subtle,
                                                    ))
                                                })
                                                .child(
                                                    div()
                                                        .w(relative(0.32))
                                                        .min_w(px(110.0))
                                                        .max_w(px(200.0))
                                                        .flex_none()
                                                        .font_family(mono.clone())
                                                        .child(bordered_input(
                                                            Input::new(&row.name)
                                                                .small()
                                                                .readonly(read_only)
                                                                .aria_label(format!(
                                                                    "Header name {}",
                                                                    idx + 1
                                                                )),
                                                            palette,
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .font_family(mono.clone())
                                                        .child(bordered_input(
                                                            Input::new(&row.value)
                                                                .small()
                                                                .readonly(read_only)
                                                                .aria_label(format!(
                                                                    "Header value {}",
                                                                    idx + 1
                                                                )),
                                                            palette,
                                                        )),
                                                )
                                                .child({
                                                    let remove_bg =
                                                        Hsla::from(palette.danger.opacity(0.14));
                                                    if read_only {
                                                        div()
                                                            .size(px(metrics::CONTROL_SM))
                                                            .flex_none()
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .opacity(
                                                                crate::components::disabled_opacity(
                                                                ),
                                                            )
                                                            .child(
                                                                Icon::new(IconName::X)
                                                                    .size(px(metrics::ICON_SM))
                                                                    .text_color(muted),
                                                            )
                                                            .into_any_element()
                                                    } else {
                                                        crate::components::primitives::icon_button_with_hover(
                                                                SharedString::from(format!(
                                                                    "remove-header-{row_id}"
                                                                )),
                                                                IconName::X,
                                                                metrics::CONTROL_SM,
                                                                metrics::ICON_SM,
                                                                palette.muted,
 remove_bg,
                                                                "Remove header",
                                                                palette,
                                                            )
                                                            .tooltip_text("Remove header")
                                                            .on_click(cx.listener(
                                                                move |this,
                                                                      _: &ClickEvent,
                                                                      window,
                                                                      cx| {
                                                                    this.remove_header_row(
                                                                        idx, window, cx,
                                                                    )
                                                                },
                                                            ))
                                                            .into_any_element()
                                                    }
                                                })
                                        }),
                                    ),
                                )
                            })
                            .into_any_element()
                    } else {
                        let inline_error = switch_error.or(headers_error);
                        let border = if inline_error.is_some() {
                            Hsla::from(palette.danger)
                        } else {
                            line_strong
                        };
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap(px(space::XS))
                            .child(field(
                                "Headers (JSON pairs)",
                                editor_support::wrap_editor(
                                    &self.headers,
                                    Editor::new(&self.headers)
                                        .h(px(150.0))
                                        .border_color(border)
                                        .readonly(read_only)
                                        .aria_label("Headers (JSON pairs)"),
                                    Some(self.edit_scroll.clone()),
                                ),
                                palette,
                            ))
                            .when_some(inline_error, |wrap, err| {
                                wrap.child(field_error(err, palette))
                            })
                            .into_any_element()
                    };

                    col.child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap(px(space::SM))
                            .child(mode_bar)
                            .child(body_view),
                    )
                });
        }

        let body_label = if stage == "event" {
            "Event data"
        } else {
            "Body"
        };
        let label_text = |text: &'static str| {
            div()
                .text_size(px(typography::BASE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(Hsla::from(palette.text_secondary))
                .child(text)
        };
        // The editor stretches to the remaining pane height and scrolls inside.
        let body_editor: AnyElement = if decoded_mode {
            let editable = draft.decoded.as_ref().is_some_and(|d| d.editable);
            let decoded_copied = self.is_copied("decoded-body");
            let decoded_status = inspect_json_body(&draft.decoded_text);
            div()
                .flex_1()
                .min_h(px(180.0))
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(space::MD))
                                .child(label_text("Decoded response body"))
                                .children(json_status_pill(&decoded_status, palette)),
                        )
                        .child(
                            Button::new("copy-decoded-body")
                                .label(if decoded_copied { "Copied" } else { "Copy" })
                                .icon(Icon::new(if decoded_copied {
                                    IconName::Check
                                } else {
                                    IconName::Copy
                                }))
                                .small()
                                .ghost()
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    let text = this.decoded.read(cx).value().to_string();
                                    this.copy_text("decoded-body", text, window, cx);
                                })),
                        ),
                )
                .child(
                    div().flex_1().min_h(px(140.0)).child(
                        editor_support::wrap_editor(
                            &self.decoded,
                            Editor::new(&self.decoded)
                                .h(relative(1.0))
                                .border_color(line_strong)
                                .readonly(!editable || read_only)
                                .aria_label("Decoded response body"),
                            Some(self.edit_scroll.clone()),
                        )
                        .h_full(),
                    ),
                )
                .into_any_element()
        } else if unavailable {
            let reason = value_str(&gate.value, "bodyUnavailableReason")
                .filter(|r| !r.is_empty())
                .unwrap_or("Body unavailable")
                .to_string();
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .child(label_text(body_label))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .p(px(space::XL))
                        .rounded(px(radii::CARD))
                        .border_1()
                        .border_color(Hsla::from(palette.line))
                        .bg(Hsla::from(palette.input))
                        .text_color(muted)
                        .text_size(px(typography::H3))
                        .child(
                            Icon::new(IconName::Info)
                                .size(px(metrics::ICON_MD))
                                .text_color(muted)
                                .flex_none(),
                        )
                        .child(div().min_w_0().child(reason)),
                )
                .into_any_element()
        } else {
            let locked = draft.decoded.is_some() || read_only;
            let body_copied = self.is_copied("edit-body");
            let json_status = inspect_json_body(&draft.body);
            let can_format = !locked && matches!(json_status, JsonBodyStatus::ValidJson);
            let format_tooltip = if locked {
                "Body is read-only"
            } else {
                match json_status {
                    JsonBodyStatus::ValidJson => {
                        "Format JSON (unchanged JSON keeps its original bytes)"
                    }
                    JsonBodyStatus::Empty => "Enter JSON to format",
                    JsonBodyStatus::InvalidJson(_) | JsonBodyStatus::PlainText => {
                        "Body is not valid JSON"
                    }
                }
            };
            let body_border = if matches!(json_status, JsonBodyStatus::InvalidJson(_)) {
                Hsla::from(palette.q_warn)
            } else {
                line_strong
            };
            div()
                .flex_1()
                .min_h(px(180.0))
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(space::MD))
                                .min_w_0()
                                .child(label_text(body_label))
                                .children(json_status_pill(&json_status, palette)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(space::XS))
                                .child(
                                    Button::new("copy-edit-body")
                                        .label(if body_copied { "Copied" } else { "Copy" })
                                        .icon(Icon::new(if body_copied {
                                            IconName::Check
                                        } else {
                                            IconName::Copy
                                        }))
                                        .small()
                                        .ghost()
                                        .cursor_pointer()
                                        .on_click(cx.listener(
                                            |this, _: &ClickEvent, window, cx| {
                                                let text = this.body.read(cx).value().to_string();
                                                this.copy_text("edit-body", text, window, cx);
                                            },
                                        )),
                                )
                                .child(
                                    Button::new("format-json")
                                        .label("Format JSON")
                                        .small()
                                        .tooltip(format_tooltip)
                                        .disabled(!can_format)
                                        .when(can_format, |b| b.cursor_pointer())
                                        .on_click(cx.listener(
                                            |this, _: &ClickEvent, window, cx| {
                                                this.format_body(window, cx)
                                            },
                                        )),
                                ),
                        ),
                )
                .child(
                    div().flex_1().min_h(px(140.0)).child(
                        editor_support::wrap_editor(
                            &self.body,
                            Editor::new(&self.body)
                                .h(relative(1.0))
                                .border_color(body_border)
                                .readonly(locked)
                                .aria_label(body_label),
                            Some(self.edit_scroll.clone()),
                        )
                        .h_full(),
                    ),
                )
                .into_any_element()
        };
        fields = fields.child(body_editor);

        let edit_pane = div()
            .id("editor-edit-pane")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .p(px(space::XL))
            .overflow_y_scroll()
            .track_scroll(&self.edit_scroll)
            .when(stage == "event", |pane| {
                pane.child(self.render_event_history(&gate.token, palette, window, cx))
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
                        .when(stacked, |wrap| {
                            wrap.min_h(px(110.0)).max_h(relative(0.32)).border_b_1()
                        })
                        .border_color(Hsla::from(palette.line))
                        .flex()
                        .flex_col()
                        .child(pane),
                )
            })
            .children(request_splitter)
            .child(edit_pane);

        let dirty = ended.is_none() && draft.is_dirty(gate);
        let drop_label = if self.model.busy && self.pending_action == Some(GateAction::Drop) {
            "Dropping"
        } else {
            "Drop connection"
        };
        let continue_label = if self.model.busy && self.pending_action == Some(GateAction::Continue)
        {
            "Continuing"
        } else {
            "Continue ⌘↵"
        };
        let footer_bar = match ended {
            Some(_) => {
                footer(palette)
                    .child(
                        div()
                            .mr_auto()
                            .text_color(muted)
                            .child("Connection closed — nothing to continue or drop."),
                    )
                    .child(
                        Button::new("dismiss-ended")
                            .label("Dismiss ⌘↵")
                            .primary()
                            .px(px(space::XL))
                            .tooltip("Dismiss this disconnected item (⌘↵)")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.dismiss(window, cx)
                            })),
                    )
            }
            None => footer(palette)
                .child(
                    Button::new("drop-gate")
                        .label(drop_label)
                        .icon(Icon::new(IconName::Unplug))
                        .danger()
                        .outline()
                        .px(px(space::LG))
                        .tooltip("Abort and close this connection (⇧⌘⌫)")
                        .disabled(self.model.busy)
                        .when(!self.model.busy, |b| b.cursor_pointer())
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.resolve(GateAction::Drop, window, cx)
                        })),
                )
                // "Reset draft" only exists while there is something to reset.
                .when(dirty, |f| {
                    f.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .child(crate::components::pill("Edited", palette.q_warn, palette))
                            .child(
                                Button::new("reset-draft")
                                    .label("Reset draft")
                                    .icon(Icon::new(IconName::RotateCcw))
                                    .small()
                                    .ghost()
                                    .tooltip("Restore original intercepted values")
                                    .disabled(self.model.busy)
                                    .when(!self.model.busy, |b| b.cursor_pointer())
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.reset_draft(window, cx)
                                    })),
                            ),
                    )
                })
                .child(div().flex_1())
                .child(
                    Button::new("continue-gate")
                        .label(continue_label)
                        .icon(Icon::new(IconName::Play))
                        .primary()
                        .px(px(space::XL))
                        .tooltip("Apply edits and continue (⌘↵)")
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
                        .gap(px(space::MD))
                        .px(px(space::XL))
                        .pt(px(space::LG))
                        .pb(px(0.0))
                        .child(context_box)
                        .children(ended_alert),
                )
                .child(panes)
                .child(footer_bar),
            SharedString::from(format!("paused-editor-{}", gate.token)),
            theme_motion::CONTENT_SWAP_MS,
        )
        .into_any_element()
    }
}

fn http_status_phrase(code: u16) -> Option<&'static str> {
    Some(match code {
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => return None,
    })
}

fn json_status_pill(status: &JsonBodyStatus, palette: &StreamglassPalette) -> Option<AnyElement> {
    match status {
        JsonBodyStatus::Empty => None,
        JsonBodyStatus::ValidJson => {
            Some(crate::components::pill("JSON", palette.q_ok, palette).into_any_element())
        }
        JsonBodyStatus::InvalidJson(pos) => Some(
            crate::components::pill(format!("Invalid JSON · {pos}"), palette.q_warn, palette)
                .into_any_element(),
        ),
        JsonBodyStatus::PlainText => {
            Some(crate::components::pill("Plain text", palette.muted, palette).into_any_element())
        }
    }
}

fn pill(icon: IconName, label: SharedString, color: Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(space::XS))
        .px(px(space::SM))
        .h(px(metrics::BADGE_HEIGHT))
        .rounded(px(radii::PILL))
        .border_1()
        .border_color(color.opacity(0.45))
        .bg(color.opacity(0.12))
        .text_color(color)
        .text_size(px(typography::BADGE))
        .font_weight(FontWeight::SEMIBOLD)
        .child(Icon::new(icon).size(px(metrics::ICON_SM)).text_color(color))
        .child(label)
}

fn code_block(text: String, mono: SharedString, palette: &StreamglassPalette) -> gpui_kit::Div {
    div()
        .p(px(space::MD))
        .pr(px(72.0))
        .rounded(px(radii::INPUT))
        .bg(Hsla::from(palette.input))
        .border_1()
        .border_color(Hsla::from(palette.line_subtle))
        .font_family(mono)
        .text_size(px(typography::H3))
        .child(text)
}

fn mode_button(id: &'static str, label: &'static str, active: bool) -> Button {
    let button = Button::new(id).label(label).small();
    if active {
        button.primary()
    } else {
        button.ghost()
    }
}

impl PausedWindow {
    fn render_confirm_drop_all(
        &self,
        live_count: usize,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.confirm_drop_all || live_count == 0 {
            return None;
        }
        let title = if live_count == 1 {
            "Drop paused connection?".to_string()
        } else {
            format!("Drop all {live_count} paused connections?")
        };
        let confirm_label = if live_count == 1 {
            "Drop connection".to_string()
        } else {
            format!("Drop all ({live_count})")
        };
        let closing = self.confirm_drop_all_closing;
        let dialog = DialogFrame::new(400.0, palette)
            .id("drop-all-dialog")
            .closing(closing)
            .child(
                DialogHeader::new(title, palette)
                    .glyph(IconName::Unplug, palette.danger)
                    .message(
                        "Every queued request, response, or SSE event will be aborted. Unsent local edits will be discarded. Disconnected entries stay until dismissed.",
                    ),
            )
            .child(
                DialogFooter::new(palette)
                    .child(cancel_button(
                        "drop-all-cancel",
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.dismiss_confirm_drop_all(window, cx);
                        }),
                    ))
                    .child(
                        Button::new("drop-all-confirm")
                            .label(confirm_label)
                            .icon(Icon::new(IconName::Unplug))
                            .danger()
                            .px(px(space::XL))
                            .disabled(closing)
                            .when(!closing, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.run_bulk(BulkAction::DropAll, window, cx)
                            })),
                    ),
            );
        Some(
            div()
                .id("drop-all-overlay")
                .absolute()
                .inset_0()
                .child(crate::components::dialog_backdrop(
                    "drop-all-backdrop",
                    palette,
                    closing,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.dismiss_confirm_drop_all(window, cx);
                    }),
                ))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(px(space::XL))
                        .child(dialog),
                )
                .into_any_element(),
        )
    }
}

impl Render for PausedWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let viewport_width = zoom::logical(window.viewport_size().width);
        let stacked = viewport_width <= STACK_WIDTH;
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
        let progress_banner = self
            .bulk_progress
            .as_ref()
            .map(|progress| banner(BannerTone::Info, progress.label(), Vec::new(), &palette));

        let live_count = self.model.live_gates().len();
        let lost_count = self.model.lost.len();
        let header_summary: AnyElement = if live_count == 0 && lost_count == 0 {
            div()
                .text_size(px(typography::H3))
                .text_color(Hsla::from(palette.muted))
                .child("Nothing paused")
                .into_any_element()
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(space::SM))
                .when(live_count > 0, |row| {
                    row.child(pill(
                        IconName::Pause,
                        format!("{live_count} paused").into(),
                        palette.accent.into(),
                    ))
                })
                .when(lost_count > 0, |row| {
                    row.child(pill(
                        IconName::Unplug,
                        format!("{lost_count} disconnected").into(),
                        palette.q_warn.into(),
                    ))
                })
                .into_any_element()
        };

        let current = self
            .model
            .current()
            .map(|entry| (entry.gate.clone(), entry.ended.cloned()));
        let has_current = current.is_some();
        let notice_banner = (progress_banner.is_none()
            && self.model.error.is_empty()
            && has_current
            && !self.model.notice.is_empty())
        .then(|| {
            let dismiss = Button::new("dismiss-notice")
                .label("Dismiss")
                .small()
                .ghost()
                .cursor_pointer()
                .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                    this.model.notice.clear();
                    cx.notify();
                }))
                .into_any_element();
            banner(
                BannerTone::Info,
                self.model.notice.clone(),
                vec![dismiss],
                &palette,
            )
        });
        let detail: AnyElement = if !self.model.loaded {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(space::XXXL))
                .text_color(Hsla::from(palette.muted))
                .child("Connecting")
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

        let confirm_dialog = self.render_confirm_drop_all(live_count, &palette, cx);
        let _ = &self.store;
        window_drag_root(div().id("paused-window"))
            .relative()
            .key_context(contexts::PAUSED_WINDOW)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key.as_str() == "escape"
                    && !event.keystroke.modifiers.modified()
                    && this.confirm_drop_all
                {
                    cx.stop_propagation();
                    this.dismiss_confirm_drop_all(window, cx);
                    return;
                }
                if this.confirm_drop_all
                    || this.model.busy
                    || !this.focus_handle.is_focused(window)
                    || event.keystroke.modifiers.modified()
                {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "up" => {
                        cx.stop_propagation();
                        this.select_relative(-1, window, cx);
                    }
                    "down" => {
                        cx.stop_propagation();
                        this.select_relative(1, window, cx);
                    }
                    _ => {}
                }
            }))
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
                if this.confirm_drop_all || this.model.busy {
                    return;
                }
                if let Some(entry) = this.model.current() {
                    if entry.ended.is_some() {
                        this.dismiss(window, cx);
                    } else {
                        this.resolve(GateAction::Continue, window, cx);
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &actions::DropGate, window, cx| {
                if !this.confirm_drop_all
                    && !this.model.busy
                    && this
                        .model
                        .current()
                        .is_some_and(|entry| entry.ended.is_none())
                {
                    this.resolve(GateAction::Drop, window, cx);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(Hsla::from(palette.bg))
            .text_color(Hsla::from(palette.text))
            .text_size(px(typography::BASE))
            .child(window_header("Breakpoints", header_summary, &palette))
            .children(progress_banner)
            .children(error)
            .children(notice_banner)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(stacked, |layout| layout.flex_col())
                    .child(self.render_rail(stacked, &palette, cx))
                    .child(div().flex_1().min_w_0().min_h_0().child(detail)),
            )
            .children(confirm_dialog)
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
    fn wait_urgency_thresholds() {
        assert_eq!(wait_urgency(-1_000), WaitUrgency::Calm);
        assert_eq!(wait_urgency(0), WaitUrgency::Calm);
        assert_eq!(wait_urgency(29_999), WaitUrgency::Calm);
        assert_eq!(wait_urgency(30_000), WaitUrgency::Warning);
        assert_eq!(wait_urgency(59_999), WaitUrgency::Warning);
        assert_eq!(wait_urgency(60_000), WaitUrgency::Critical);
        assert_eq!(wait_urgency(125_000), WaitUrgency::Critical);
    }

    #[test]
    fn request_pane_is_clamped_between_220px_and_55_percent() {
        // 1300px window: 1000px editor area (300px rail) -> 550px max.
        assert_eq!(request_pane_max(1300.0), 550.0);
        // Very narrow windows keep the minimum instead of a negative range.
        assert_eq!(request_pane_max(400.0), REQUEST_PANE_MIN);
        // The request pane starts at 45% of the editor area, inside the limits.
        assert_eq!(request_pane_default(1300.0), 450.0);
        assert_eq!(request_pane_default(400.0), REQUEST_PANE_MIN);
        let mut split = SplitterState::new(
            SplitterAxis::Vertical,
            300.0,
            REQUEST_PANE_MIN,
            request_pane_max(1300.0),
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

    #[test]
    fn bulk_continue_unmodified_skips_edited_drafts_and_uses_passthrough_resolution() {
        let a = request_gate("a", 10);
        let b = request_gate("b", 20);
        let c = request_gate("c", 30);
        let bridge = mock(vec![a.clone(), b.clone(), c.clone()]);
        let mut model = PausedModel::new(Some("a".into()));
        model.apply_snapshot(&[c.clone(), a.clone(), b.clone()], &[], 40);

        // Edit `b` so only `a` and `c` are unmodified (oldest-first: `a`, then `c`).
        assert!(model.update_draft("b", |d| d.method = "PUT".into()));
        assert_eq!(
            model.bulk_tokens(BulkAction::ContinueUnmodified),
            vec!["a".to_string(), "c".to_string()]
        );
        assert_eq!(
            PausedModel::bulk_resolution(BulkAction::ContinueUnmodified),
            GateResolution::Continue {
                value: None,
                decoded: None,
                mcp: false,
                approval: None,
            }
        );

        let progress = model.resolve_bulk(&bridge, BulkAction::ContinueUnmodified);
        assert_eq!(progress.total, 2);
        assert_eq!(progress.succeeded, 2);
        assert_eq!(progress.disappeared, 0);
        assert_eq!(progress.failed, 0);
        assert_eq!(model.notice, "Continued 2 gates (1 edited kept).");
        assert!(model.error.is_empty());

        // `b` remains queued with its local edits intact and becomes selected.
        let remaining: Vec<_> = model
            .live_gates()
            .into_iter()
            .map(|g| g.token.clone())
            .collect();
        assert_eq!(remaining, vec!["b".to_string()]);
        assert_eq!(model.selected.as_deref(), Some("b"));
        assert_eq!(model.draft("b").unwrap().method, "PUT");
        assert_eq!(
            bridge
                .calls()
                .into_iter()
                .filter(|c| c == "resolve_gate")
                .count(),
            2
        );
    }

    #[test]
    fn bulk_drop_all_drops_all_live_gates_and_leaves_disconnected() {
        let a = request_gate("a", 10);
        let b = request_gate("b", 20);
        let c = request_gate("c", 30);
        let bridge = mock(vec![b.clone(), c.clone()]);
        let mut model = PausedModel::new(None);
        model.apply_snapshot(
            &[a.clone(), b.clone(), c.clone()],
            &[
                row("rec-a", "paused", None),
                row("rec-b", "paused", None),
                row("rec-c", "paused", None),
            ],
            40,
        );
        // `a` disconnects before Drop all runs; `b` is edited.
        model.apply_snapshot(
            &[b.clone(), c.clone()],
            &[
                row("rec-a", "error", Some("Client disconnected")),
                row("rec-b", "paused", None),
                row("rec-c", "paused", None),
            ],
            50,
        );
        model.update_draft("b", |d| d.url = "https://edited.example.test/".into());
        assert_eq!(
            model.bulk_tokens(BulkAction::DropAll),
            vec!["b".to_string(), "c".to_string()]
        );

        let progress = model.resolve_bulk(&bridge, BulkAction::DropAll);
        assert_eq!(progress.total, 2);
        assert_eq!(progress.succeeded, 2);
        assert!(model.live_gates().is_empty());
        assert_eq!(model.lost.len(), 1);
        assert_eq!(model.lost[0].gate.token, "a");
        assert_eq!(model.notice, "Dropped 2 connections.");
    }

    #[test]
    fn bulk_step_handles_disappeared_gates_and_errors_and_progress_label() {
        let a = request_gate("a", 10);
        let b = request_gate("b", 20);
        let c = request_gate("c", 30);
        let d = request_gate("d", 40);
        let mut model = PausedModel::new(None);
        model.apply_snapshot(&[a, b, c, d], &[], 50);

        let mut progress = BulkProgress {
            action: BulkAction::ContinueUnmodified,
            current: 3,
            total: 10,
            succeeded: 0,
            disappeared: 0,
            failed: 0,
            last_error: None,
        };
        assert_eq!(progress.label(), "Continuing 3 of 10");
        progress.action = BulkAction::DropAll;
        assert_eq!(progress.label(), "Dropping 3 of 10");

        // Gate disappeared mid-run (stale_gate Conflict or NotFound) keeps going.
        assert!(model.record_bulk_step("a", Ok(()), &mut progress));
        assert!(model.record_bulk_step(
            "b",
            Err(BridgeError::Conflict(
                "Breakpoint is no longer pending".into()
            )),
            &mut progress,
        ));
        assert!(model.record_bulk_step(
            "c",
            Err(BridgeError::Io("socket closed".into())),
            &mut progress,
        ));
        // Unavailable aborts the remaining steps.
        assert!(!model.record_bulk_step(
            "d",
            Err(BridgeError::Unavailable("engine offline".into())),
            &mut progress,
        ));
        assert_eq!(
            (progress.succeeded, progress.disappeared, progress.failed),
            (1, 1, 2)
        );
        model.finish_bulk(&progress, 0);
        assert!(model.error.contains("Dropped 1 connection"));
        assert!(model.error.contains("1 already closed"));
        assert!(model.error.contains("2 failed: engine offline"));
        assert!(model.notice.is_empty());

        // When gates only disappeared mid-run without errors, a notice (not an error) is shown.
        let mut model2 = PausedModel::new(None);
        let g1 = request_gate("g1", 10);
        let g2 = request_gate("g2", 20);
        let bridge2 = mock(vec![g1.clone(), g2.clone()]);
        model2.apply_snapshot(&[g1, g2], &[], 30);
        bridge2.fail_next(BridgeError::Conflict(
            "Breakpoint is no longer pending".into(),
        ));
        let p2 = model2.resolve_bulk(&bridge2, BulkAction::ContinueUnmodified);
        assert_eq!((p2.succeeded, p2.disappeared, p2.failed), (1, 1, 0));
        assert!(model2.error.is_empty());
        assert_eq!(model2.notice, "Continued 1 gate (1 already closed).");
    }
}
