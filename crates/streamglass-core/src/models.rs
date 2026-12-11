//! Core domain models, wire/storage DTOs, validation, and extension traits for Streamglass.
//!
//! All serde shapes maintain 1-to-1 JSON compatibility with the Python reference backend.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::str::FromStr;
use std::sync::LazyLock;
use std::vec::IntoIter;

use base64::engine::general_purpose::STANDARD;
use regex::Regex;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use thiserror::Error;
use uuid::Uuid;

static MAP_REMOTE_HOST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\[[0-9A-Fa-f:.]+\]|[A-Za-z0-9._-]+)$").expect("valid Map Remote host regex")
});

pub(crate) static JSON_PATH_STEP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^(\.([A-Za-z_$][\w$-]*|\*)|\[(\d+|\*|"(?:[^"\\]|\\.)*"|'[^']*')\])"#)
        .expect("valid JSONPath step regex")
});

// ---------------------------------------------------------------------------
// Global limits & constants (1-to-1 with backend/service.py & capture_sessions.py)
// ---------------------------------------------------------------------------

pub const MAX_BODY: usize = 8 * 1024 * 1024;
pub const MAX_CAPTURE: usize = 32 * 1024 * 1024;
pub const MAX_RECORDS: usize = 1000;
pub const MAX_INSPECTED_RECORDS: usize = 5000;
pub const DEFAULT_INSPECTED_MIB: u32 = 1024;
pub const INSPECTED_MIB_RANGE: (u32, u32) = (256, 4096);
pub const MAX_LIMITED_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_PINNED_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_PREVIEW: usize = 64 * 1024;
pub const MAX_EVENT: usize = 8 * 1024 * 1024;
pub const MAX_JSON_EVENT_CHARS: usize = 1024 * 1024;
pub const DEFAULT_PROXY_PORT: u16 = 9090;
pub const DEFAULT_MANAGEMENT_PORT: u16 = 47821;

pub const SSL_INTERRUPTION_REASON: &str = "Encrypted tunnel interrupted to enable SSL inspection; reconnecting requests will be \
     inspected.";
pub const WAKE_RESET_REASON: &str = "Connection reset after the Mac woke from sleep; the client reconnects with a fresh \
     connection.";

pub const END_REASONS: &[&str] = &[
    "server-closed",
    "client-closed",
    "server-dropped",
    "stream-reset",
    "proxy-closed",
    "error",
];
pub const ENDED_STATES: &[&str] = &["complete", "error", "interrupted"];
pub const VALID_RECORD_STATES: &[&str] = &[
    "pending",
    "streaming",
    "complete",
    "error",
    "interrupted",
    "paused",
    "active",
    "connected",
];

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/// Typed revision conflict payload for optimistic concurrency (HTTP 409).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisionConflict {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflict_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_revision: Option<u64>,
}

/// Core library error type mapped to management API and MCP error envelopes.
#[must_use]
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("storage error: {0}")]
    Storage(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    RevisionRequired(String),
    #[error("{}", .0.message)]
    RevisionConflict(RevisionConflict),
    #[error("{message}")]
    Conflict { code: String, message: String },
    #[error("{message}")]
    Forbidden { code: String, message: String },
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Internal(String),
}

// ---------------------------------------------------------------------------
// Capture, HTTP message, SSE, timings, and TLS metadata
// ---------------------------------------------------------------------------

/// Structured view of a retained HTTP message body and its retention bounds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct BodyRepresentation {
    pub text: String,
    pub base64: String,
    pub truncated: bool,
    pub preview_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoded_byte_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_encoding: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_stored: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_file: Option<String>,
}

/// Wire and storage representation of a captured HTTP request or response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct HttpMessage {
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default, serialize_with = "serialize_counted_text")]
    pub body: String,
    #[serde(default, serialize_with = "serialize_counted_text")]
    pub body_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoded_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_unavailable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_stored: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_truncated: Option<bool>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_counted_opt_text"
    )]
    pub body_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_preview_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_preview_encoding: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl HttpMessage {
    /// True when the full raw wire body is stored on disk under `<data_dir>/bodies/`.
    #[must_use]
    pub fn has_stored_body(&self) -> bool {
        self.body_stored.unwrap_or(false)
            && self.body_file.as_deref().is_some_and(|s| !s.is_empty())
    }

    /// Convert this message's body fields into a structured [`BodyRepresentation`].
    pub fn body_representation(&self) -> BodyRepresentation {
        let preview_only = self.body_unavailable.unwrap_or(false);
        let truncated = self.body_truncated.unwrap_or(false) || preview_only;
        let byte_length = self.body_bytes.or(self.size);
        BodyRepresentation {
            text: self.body.clone(),
            base64: self.body_base64.clone(),
            truncated,
            preview_only,
            byte_length,
            encoded_byte_length: self.encoded_size,
            preview: self.body_preview.clone(),
            preview_bytes: self.body_preview_bytes,
            preview_encoding: self.body_preview_encoding.clone(),
            unavailable_reason: self.body_unavailable_reason.clone(),
            body_stored: self.body_stored,
            body_file: self.body_file.clone(),
        }
    }

    /// Look up the first header value matching `name` case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Captured Server-Sent Event item (stored one row per event in SQLite `events`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct SseEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<bool>,
    #[serde(default)]
    pub sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarded_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processed_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_deferred: Option<bool>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SseEvent {
    /// Return a copy with `rawBase64` populated when missing, matching `backend/sse.py:wire_event`.
    #[must_use]
    pub fn to_wire_event(&self) -> Self {
        use base64::Engine as _;
        let mut out = self.clone();
        if out.raw_base64.is_none()
            && let Some(raw) = &out.raw
        {
            out.raw_base64 = Some(STANDARD.encode(raw.as_bytes()));
        }
        out
    }

    /// Return a compact copy without `raw` and `rawBase64`, matching `/api/records/{id}?compact=1`.
    #[must_use]
    pub fn to_compact(&self) -> Self {
        let mut out = self.clone();
        out.raw = None;
        out.raw_base64 = None;
        out
    }
}

/// Live phase or terminal end reason for an SSE stream (`backend/sse_status.py`).
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SseStatus {
    Connecting,
    Open,
    Streaming,
    ServerClosed,
    ClientClosed,
    ServerDropped,
    StreamReset,
    ProxyClosed,
    Error,
}

impl Display for SseStatus {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(self.as_str())
    }
}

impl FromStr for SseStatus {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "connecting" => Ok(Self::Connecting),
            "open" => Ok(Self::Open),
            "streaming" => Ok(Self::Streaming),
            _ => Self::from_end_code(s)
                .ok_or_else(|| CoreError::Validation(format!("Invalid SSE status: {s}"))),
        }
    }
}

impl SseStatus {
    /// Return the kebab-case wire string for this status.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Open => "open",
            Self::Streaming => "streaming",
            Self::ServerClosed => "server-closed",
            Self::ClientClosed => "client-closed",
            Self::ServerDropped => "server-dropped",
            Self::StreamReset => "stream-reset",
            Self::ProxyClosed => "proxy-closed",
            Self::Error => "error",
        }
    }

    /// Parse a terminal end-reason code (`server-closed`, `client-closed`, etc.).
    #[must_use]
    pub fn from_end_code(code: &str) -> Option<Self> {
        match code {
            "server-closed" => Some(Self::ServerClosed),
            "client-closed" => Some(Self::ClientClosed),
            "server-dropped" => Some(Self::ServerDropped),
            "stream-reset" => Some(Self::StreamReset),
            "proxy-closed" => Some(Self::ProxyClosed),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    /// True once the stream has reached a terminal state.
    #[must_use]
    pub fn is_ended(self) -> bool {
        !matches!(self, Self::Connecting | Self::Open | Self::Streaming)
    }

    /// Map an end message (or legacy `endReason`) to a structured end status
    /// (`sse_status.py:classify_end`).
    #[must_use]
    pub fn classify_end(text: Option<&str>) -> Self {
        let value = text.unwrap_or("").to_ascii_lowercase();
        if value.is_empty() || value == "upstream-eof" {
            return Self::ServerClosed;
        }
        if value.contains("client disconnected")
            || value.contains("stream reset by client (cancel)")
        {
            return Self::ClientClosed;
        }
        if value.contains("stream reset") {
            return Self::StreamReset;
        }
        if value.contains("server closed connection")
            || value.contains("peer closed connection")
            || value.contains("server disconnected")
            || value.contains("incomplete")
        {
            return Self::ServerDropped;
        }
        if value.contains("connection killed") || value == "killed" {
            return Self::ProxyClosed;
        }
        Self::Error
    }

    /// Compute end reason if record is in an ended state (`sse_status.py:end_reason`).
    pub fn end_reason(record: &CaptureRecord) -> Option<Self> {
        if !ENDED_STATES.contains(&record.state.as_str()) {
            return None;
        }
        if let Some(diag) = &record.sse_diagnostics
            && let Some(stored) = diag.end_reason.as_deref()
        {
            if let Some(code) = Self::from_end_code(stored) {
                return Some(code);
            }
            if record.state == "interrupted" {
                return Some(Self::ProxyClosed);
            }
            return Some(Self::classify_end(Some(stored)));
        }
        if record.state == "interrupted" {
            return Some(Self::ProxyClosed);
        }
        if record.state == "complete" {
            return Some(Self::ServerClosed);
        }
        Some(Self::classify_end(record.error.as_deref()))
    }

    /// Derive current status for an SSE record (`sse_status.py:sse_status`).
    pub fn from_record(record: &CaptureRecord) -> Self {
        if let Some(ended) = Self::end_reason(record) {
            return ended;
        }
        if let Some(diag) = &record.sse_diagnostics {
            if diag.first_event_at.is_some_and(|t| t != 0.0) || record.event_count > 0 {
                return Self::Streaming;
            }
            if diag.headers_at.is_some_and(|t| t != 0.0) {
                return Self::Open;
            }
        } else if record.event_count > 0 {
            return Self::Streaming;
        }
        Self::Connecting
    }

    /// Populate terminal `sseDiagnostics` fields once when an SSE record finishes
    /// (`sse_status.py:finish`).
    pub fn finish_diagnostics(record: &mut CaptureRecord) {
        if !ENDED_STATES.contains(&record.state.as_str()) {
            return;
        }
        let Some(diag) = record.sse_diagnostics.as_mut() else {
            return;
        };
        if diag.ended_at.is_some() {
            return;
        }
        let mut detail = record
            .error
            .as_deref()
            .or(record.interruption_reason.as_deref())
            .unwrap_or("")
            .to_string();
        let valid_stored = diag
            .end_reason
            .as_deref()
            .and_then(Self::from_end_code)
            .is_some();
        if !valid_stored {
            if detail.is_empty() {
                detail = diag.end_reason.clone().unwrap_or_default();
            }
            let code = if record.state == "interrupted" {
                Self::ProxyClosed
            } else if record.state == "complete" {
                Self::ServerClosed
            } else {
                Self::classify_end(Some(&detail))
            };
            diag.end_reason = Some(code.as_str().to_string());
        }
        diag.end_detail = Some(detail);
        diag.ended_at = record.ended_at;
    }
}

/// Summary statistics over inter-event SSE gaps in milliseconds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GapStatsSnapshot {
    pub count: usize,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

/// SSE stream diagnostics (`record.sseDiagnostics`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct SseDiagnostics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_event_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<f64>,
    #[serde(default)]
    pub event_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_stats: Option<GapStatsSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<f64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Per-request timing breakdown in epoch ms and derived durations (`backend/timings.py`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TimingBreakdown {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_start: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_start: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp_setup: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_setup: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_sent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_headers: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_end: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_ms: Option<f64>,
}

/// Structured TLS handshake failure metadata (`service.py:911-953`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TlsFailureInfo {
    pub side: String,
    pub reason: String,
    pub at: f64,
    pub likely_cause: String,
}

/// Record of a traffic rule that modified or blocked a flow (`traffic_rules.py:146-150`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AppliedRule {
    #[serde(rename = "type")]
    pub rule_type: String,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// OS process/application attribution metadata attached to local captures.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ApplicationInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ApplicationInfo {
    /// Return a copy without the `icon` field (used in `/api/state` table rows).
    pub fn without_icon(&self) -> Self {
        let mut out = self.clone();
        out.icon = None;
        out
    }
}

/// Validated device identity for loopback clients (simulators, emulators, USB devices).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeviceIdentity {
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub device_kind: Option<String>,
}

impl DeviceIdentity {
    /// Validate device identity from a resolver response (`service.py:48-60`).
    /// Only loopback clients (`client_is_local == true`) can carry a device identity.
    pub fn validate(client_is_local: bool, raw: Option<&Value>) -> Self {
        if !client_is_local {
            return Self::default();
        }
        let Some(obj) = raw.and_then(Value::as_object) else {
            return Self::default();
        };
        let Some(identifier) = obj.get("id").and_then(Value::as_str) else {
            return Self::default();
        };
        let Some(name) = obj.get("name").and_then(Value::as_str) else {
            return Self::default();
        };
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > 128
            || name.chars().any(|c| (c as u32) < 32 || c as u32 == 127)
        {
            return Self::default();
        }
        let Some((prefix, suffix)) = identifier.split_once(':') else {
            return Self::default();
        };
        if suffix.is_empty()
            || suffix.len() > 200
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'-'))
        {
            return Self::default();
        }
        let (expected_kind, expected_platform) = match prefix {
            "ios-simulator" => ("iosSimulator", "ios"),
            "android-emulator" => ("androidEmulator", "android"),
            "android-device" => ("androidDevice", "android"),
            _ => return Self::default(),
        };
        if let Some(kind_val) = obj.get("kind")
            && kind_val.as_str() != Some(expected_kind)
        {
            return Self::default();
        }
        if let Some(platform_val) = obj.get("platform")
            && platform_val.as_str() != Some(expected_platform)
        {
            return Self::default();
        }
        Self {
            device_id: Some(identifier.to_string()),
            device_name: Some(trimmed.to_string()),
            device_kind: Some(expected_kind.to_string()),
        }
    }
}

/// Capture highlight & note (`productivity.py:198-202`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CaptureAnnotation {
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub color: String,
}

pub type CaptureNote = CaptureAnnotation;

pub fn validate_annotation(value: &CaptureAnnotation) -> Result<CaptureAnnotation, CoreError> {
    if !matches!(
        value.color.as_str(),
        "" | "blue" | "green" | "amber" | "red" | "purple"
    ) {
        return Err(CoreError::Validation(
            "Expected note and a supported highlight color".to_string(),
        ));
    }
    if value.note.chars().count() > 8000 {
        return Err(CoreError::Validation("Invalid note".to_string()));
    }
    Ok(value.clone())
}

fn default_request_kind() -> String {
    "request".to_string()
}

/// Complete retained capture record (in memory, SQLite `records`, and archive v2/v1 export).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CaptureRecord {
    pub id: String,
    /// Sequential request number shown in the traffic table's ID column (starts at 1). Assigned
    /// by the engine when a capture is first saved; absent on records from older versions until
    /// they are loaded again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default = "default_request_kind")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_encrypted: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssl_inspected: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub url: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default)]
    pub device: String,
    pub started_at: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    pub state: String,
    #[serde(default)]
    pub event_count: u64,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "serialize_record_events"
    )]
    pub events: Vec<SseEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interruption_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_failure: Option<TlsFailureInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_warning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied_rules: Option<Vec<AppliedRule>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<HttpMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<HttpMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timings: Option<TimingBreakdown>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_size_encoded: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_size_encoded: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<ApplicationInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_is_local: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<CaptureAnnotation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    /// In the sidebar's Saved list. Kept like a pinned capture: it is not evicted and survives
    /// Clear and startup clearing; only deleting it (or removing it from Saved) removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_sse: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sse_diagnostics: Option<SseDiagnostics>,
    /// Relative filename under `<data_dir>/bodies/` containing spilled SSE events (NDJSON).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_file: Option<String>,
    /// Number of SSE events written to [`Self::events_file`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spilled_event_count: Option<u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl CaptureRecord {
    pub fn is_pinned(&self) -> bool {
        self.pinned.unwrap_or(false)
    }

    pub fn is_saved(&self) -> bool {
        self.saved.unwrap_or(false)
    }

    /// Pinned or saved: exempt from eviction and from clearing unpinned captures.
    pub fn is_kept(&self) -> bool {
        self.is_pinned() || self.is_saved()
    }

    /// True if flagged SSE, has events, or response has `text/event-stream` (`service.py:78-81`).
    pub fn is_sse_record(&self) -> bool {
        if self.is_sse.unwrap_or(false) || !self.events.is_empty() || self.event_count > 0 {
            return true;
        }
        self.response
            .as_ref()
            .map(|r| {
                r.headers.iter().any(|(k, v)| {
                    k.eq_ignore_ascii_case("content-type")
                        && v.to_ascii_lowercase().contains("text/event-stream")
                })
            })
            .unwrap_or(false)
    }

    /// Extract lowercased media type before `;`, up to 256 chars (`service.py:84-88`).
    pub fn content_type(&self, direction: &str) -> String {
        let msg = match direction {
            "request" => self.request.as_ref(),
            "response" => self.response.as_ref(),
            _ => None,
        };
        let Some(msg) = msg else {
            return String::new();
        };
        for (name, value) in &msg.headers {
            if name.eq_ignore_ascii_case("content-type") {
                let media = value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                return media.chars().take(256).collect();
            }
        }
        String::new()
    }

    /// Infer device platform from `deviceKind` first, then `User-Agent` (`service.py:63-75`).
    pub fn device_platform(&self) -> Option<&'static str> {
        match self.device_kind.as_deref() {
            Some("iosSimulator") => return Some("ios"),
            Some("androidEmulator") | Some("androidDevice") => return Some("android"),
            _ => {}
        }
        let Some(req) = &self.request else {
            return None;
        };
        let agent = req
            .headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("user-agent"))
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if agent.contains("android") {
            return Some("android");
        }
        if agent.contains("iphone") || agent.contains("ipad") || agent.contains("ipod") {
            return Some("ios");
        }
        if agent.contains("macintosh") || agent.contains("mac os x") {
            return Some("mac");
        }
        None
    }

    /// Export copy ensuring every SSE event carries `rawBase64` (`sse.py:107-109`).
    pub fn exported(&self) -> Self {
        let mut out = self.clone();
        if !out.events.is_empty() {
            out.events = out.events.iter().map(SseEvent::to_wire_event).collect();
        }
        out
    }

    /// JSON payload stored in SQLite `records` table with `events: []`.
    ///
    /// Events live in their own rows, so they are written as an empty array without being
    /// serialized. The output is byte-for-byte what serializing the full record and replacing
    /// `events` with `[]` produced, but its cost no longer grows with the number of SSE events.
    pub fn storage_payload_json(&self) -> Result<String, CoreError> {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                OMIT_RECORD_EVENTS.with(|flag| flag.set(self.0));
            }
        }
        let _restore = Restore(OMIT_RECORD_EVENTS.with(|flag| flag.replace(true)));
        let mut out = serde_json::to_string(self)?;
        if self.events.is_empty() && out.ends_with('}') {
            // `events` is skipped when empty; the stored payload always carries it last.
            out.pop();
            out.push_str(",\"events\":[]}");
        }
        Ok(out)
    }

    /// Exact byte length of [`Self::storage_payload_json`], without building the JSON.
    ///
    /// The record is serialized into a sink that only counts. The three large text fields of
    /// every message (`body`, `bodyBase64`, `bodyPreview`) are not copied through it: their
    /// escaped length is measured by [`json_escaped_len`] and added, which is the length
    /// `serde_json` writes for them.
    pub fn storage_payload_len(&self) -> Result<usize, CoreError> {
        struct Counter(usize);
        impl std::io::Write for Counter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0 += buf.len();
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        struct Restore(bool, bool, usize);
        impl Drop for Restore {
            fn drop(&mut self) {
                OMIT_RECORD_EVENTS.with(|flag| flag.set(self.0));
                COUNT_TEXT_ONLY.with(|flag| flag.set(self.1));
                COUNTED_TEXT_EXTRA.with(|extra| extra.set(self.2));
            }
        }
        let _restore = Restore(
            OMIT_RECORD_EVENTS.with(|flag| flag.replace(true)),
            COUNT_TEXT_ONLY.with(|flag| flag.replace(true)),
            COUNTED_TEXT_EXTRA.with(|extra| extra.replace(0)),
        );
        let mut counter = Counter(0);
        serde_json::to_writer(&mut counter, self)?;
        let mut len = counter.0 + COUNTED_TEXT_EXTRA.with(Cell::get);
        if self.events.is_empty() {
            // `,"events":[]` replaces the closing brace's position, then `}` follows.
            len += ",\"events\":[]".len();
        }
        Ok(len)
    }

    /// Serialize to a JSON `Value` with `events` written as `[]`.
    pub(crate) fn to_value_without_events(&self) -> Result<Value, CoreError> {
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                OMIT_RECORD_EVENTS.with(|flag| flag.set(self.0));
            }
        }
        let _restore = Restore(OMIT_RECORD_EVENTS.with(|flag| flag.replace(true)));
        Ok(serde_json::to_value(self)?)
    }

    /// Effective device key used for filtering & `DELETE /api/records?device=` (`api.py:485`).
    #[must_use]
    pub fn effective_device(&self) -> &str {
        self.device_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.device)
    }
}

thread_local! {
    /// Set while [`CaptureRecord::storage_payload_json`] serializes, so `events` is `[]`.
    static OMIT_RECORD_EVENTS: Cell<bool> = const { Cell::new(false) };
    /// Set while [`CaptureRecord::storage_payload_len`] counts: message text fields are measured
    /// instead of written.
    static COUNT_TEXT_ONLY: Cell<bool> = const { Cell::new(false) };
    /// Escaped bytes of the text fields measured so far while `COUNT_TEXT_ONLY` is set.
    static COUNTED_TEXT_EXTRA: Cell<usize> = const { Cell::new(0) };
}

/// Extra bytes `serde_json` adds when escaping each byte value inside a JSON string.
const JSON_ESCAPE_EXTRA: [u8; 256] = {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 0x20 {
        table[i] = match i {
            8 | 9 | 10 | 12 | 13 => 1,
            _ => 5,
        };
        i += 1;
    }
    table[b'"' as usize] = 1;
    table[b'\\' as usize] = 1;
    table
};

/// Bytes `serde_json` writes for `text` between its quotes: every byte, plus the extra bytes of
/// escapes (`\"` and `\\` take two; control characters take two when they have a short escape
/// and six otherwise).
#[must_use]
pub fn json_escaped_len(text: &str) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const CTRL: u64 = 0x2020_2020_2020_2020;
    const QUOTE: u64 = 0x2222_2222_2222_2222;
    const BACKSLASH: u64 = 0x5c5c_5c5c_5c5c_5c5c;

    let bytes = text.as_bytes();
    let mut extra = 0usize;
    let mut chunks = bytes.chunks_exact(8);
    for chunk in &mut chunks {
        let word = u64::from_ne_bytes(chunk.try_into().unwrap());
        let has_ctrl = word.wrapping_sub(CTRL) & !word & HI;
        let q = word ^ QUOTE;
        let has_quote = q.wrapping_sub(LO) & !q & HI;
        let bs = word ^ BACKSLASH;
        let has_bs = bs.wrapping_sub(LO) & !bs & HI;
        if (has_ctrl | has_quote | has_bs) != 0 {
            for &byte in chunk {
                extra += usize::from(JSON_ESCAPE_EXTRA[usize::from(byte)]);
            }
        }
    }
    for &byte in chunks.remainder() {
        extra += usize::from(JSON_ESCAPE_EXTRA[usize::from(byte)]);
    }
    bytes.len() + extra
}

fn serialize_counted_text<S: Serializer>(text: &String, serializer: S) -> Result<S::Ok, S::Error> {
    if COUNT_TEXT_ONLY.with(Cell::get) {
        COUNTED_TEXT_EXTRA.with(|extra| extra.set(extra.get() + json_escaped_len(text)));
        serializer.serialize_str("")
    } else {
        serializer.serialize_str(text)
    }
}

fn serialize_counted_opt_text<S: Serializer>(
    text: &Option<String>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match text {
        Some(text) => serialize_counted_text(text, serializer),
        None => serializer.serialize_none(),
    }
}

fn serialize_record_events<S: Serializer>(
    events: &[SseEvent],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if OMIT_RECORD_EVENTS.with(Cell::get) {
        serializer.collect_seq(std::iter::empty::<&SseEvent>())
    } else {
        serializer.collect_seq(events)
    }
}

/// Check if an SSE event's `data` is valid JSON under Streamglass's rules (`service.py:98-106`).
pub fn is_json_event_data(event: &SseEvent) -> bool {
    let Some(data) = event.data.as_deref() else {
        return false;
    };
    if data.is_empty() || data.chars().count() > MAX_JSON_EVENT_CHARS {
        return false;
    }
    serde_json::from_str::<Value>(data).is_ok()
}

// ---------------------------------------------------------------------------
// Breakpoint / Script Rules & Folders
// ---------------------------------------------------------------------------

pub const MAX_RULES: usize = 500;
pub const MAX_FOLDERS: usize = 500;
pub const MAX_FOLDER_DEPTH: usize = 8;
pub const RULE_BUNDLE_FORMAT: &str = "streamglass-rules";
pub const RULE_BUNDLE_VERSION: i64 = 1;
pub const MAX_RULE_BUNDLE_FILES: usize = 500;
pub const MAX_RULE_BUNDLE_BYTES: usize = 16 * 1024 * 1024;

/// Counts of imported rules returned by `POST /api/rules/import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleImportSummary {
    pub breakpoints: usize,
    pub scripts: usize,
}

/// Build a portable `.sgrules` v1 JSON bundle from selected breakpoint/script rules.
pub fn build_rule_bundle(rules: &[Rule]) -> Value {
    let entries: Vec<Value> = rules
        .iter()
        .map(|rule| {
            let name = rule.extra.get("name").and_then(Value::as_str).unwrap_or("");
            let method = if rule.method.is_empty() {
                "*"
            } else {
                rule.method.as_str()
            };
            serde_json::json!({
                "name": name,
                "pattern": rule.pattern,
                "method": method,
                "stages": rule.stages,
                "breakpoint": rule.breakpoint != Some(false),
                "script": rule.script.as_deref().unwrap_or(""),
            })
        })
        .collect();
    serde_json::json!({
        "format": RULE_BUNDLE_FORMAT,
        "version": RULE_BUNDLE_VERSION,
        "rules": entries,
    })
}

/// Breakpoint or JavaScript hook rule. Preserves unknown keys (e.g., `name`, `legacyExtra`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub id: String,
    pub pattern: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub stages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub breakpoint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Rule {
    pub fn kind(&self) -> &'static str {
        if self.breakpoint == Some(false) {
            "scripts"
        } else {
            "breakpoints"
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// Nested folder organizing breakpoint or script rules (`backend/rule_folders.py`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RuleFolder {
    pub id: String,
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expanded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<f64>,
}

pub fn valid_order(value: f64) -> bool {
    value.is_finite() && value.abs() <= 1e12
}

pub fn validate_folders(folders: Vec<RuleFolder>) -> Result<Vec<RuleFolder>, CoreError> {
    if folders.len() > MAX_FOLDERS {
        return Err(CoreError::Validation(format!(
            "Expected at most {MAX_FOLDERS} folders"
        )));
    }
    let mut cleaned = Vec::with_capacity(folders.len());
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for (idx, mut item) in folders.into_iter().enumerate() {
        if item.id.is_empty() || item.id.len() > 256 || by_id.contains_key(&item.id) {
            return Err(CoreError::Validation(
                "Folder IDs must be unique strings".to_string(),
            ));
        }
        let trimmed = item.name.trim().to_string();
        if !matches!(item.kind.as_str(), "breakpoints" | "scripts")
            || trimmed.is_empty()
            || trimmed.chars().count() > 128
        {
            return Err(CoreError::Validation(
                "Invalid folder name or kind".to_string(),
            ));
        }
        if let Some(order) = item.order
            && !valid_order(order)
        {
            return Err(CoreError::Validation(
                "Folder order must be a finite number".to_string(),
            ));
        }
        if let Some(parent) = &item.parent_id
            && parent.is_empty()
        {
            return Err(CoreError::Validation(
                "Folder parentId must be a folder id".to_string(),
            ));
        }
        item.name = trimmed;
        by_id.insert(item.id.clone(), idx);
        cleaned.push(item);
    }

    let mut names: HashSet<(String, Option<String>, String)> = HashSet::new();
    for item in &cleaned {
        if let Some(parent) = &item.parent_id {
            let Some(&p_idx) = by_id.get(parent) else {
                return Err(CoreError::Validation(
                    "Folder parentId must reference a folder of the same kind".to_string(),
                ));
            };
            if cleaned[p_idx].kind != item.kind {
                return Err(CoreError::Validation(
                    "Folder parentId must reference a folder of the same kind".to_string(),
                ));
            }
        }
        let mut depth = 1usize;
        let mut cursor = item.parent_id.as_deref();
        while let Some(cur_id) = cursor {
            depth += 1;
            if cur_id == item.id || depth > MAX_FOLDER_DEPTH {
                return Err(CoreError::Validation(format!(
                    "Folders cannot contain themselves or nest deeper than {MAX_FOLDER_DEPTH} \
                     levels"
                )));
            }
            cursor = cleaned[by_id[cur_id]].parent_id.as_deref();
        }
        let key = (
            item.kind.clone(),
            item.parent_id.clone(),
            item.name.to_lowercase(),
        );
        if !names.insert(key) {
            return Err(CoreError::Validation(
                "Folder name already exists".to_string(),
            ));
        }
    }
    Ok(cleaned)
}

pub fn validate_rules(rules: &[Rule], folders: &[RuleFolder]) -> Result<(), CoreError> {
    if rules.len() > MAX_RULES {
        return Err(CoreError::Validation(format!(
            "Expected at most {MAX_RULES} rules"
        )));
    }
    let mut ids = HashSet::new();
    for rule in rules {
        if rule.id.is_empty() || !ids.insert(&rule.id) {
            return Err(CoreError::Validation(
                "Each rule needs a unique string id".to_string(),
            ));
        }
        if rule.pattern.is_empty() || rule.pattern.chars().count() > 4096 {
            return Err(CoreError::Validation(
                "Each rule needs a URL wildcard pattern".to_string(),
            ));
        }
        if rule.stages.is_empty()
            || !rule
                .stages
                .iter()
                .all(|s| matches!(s.as_str(), "request" | "response" | "event"))
        {
            return Err(CoreError::Validation("Invalid rule stages".to_string()));
        }
        if let Some(script) = &rule.script
            && script.chars().count() > 100_000
        {
            return Err(CoreError::Validation("Script exceeds 100 KB".to_string()));
        }
        if let Some(order) = rule.order
            && !valid_order(order)
        {
            return Err(CoreError::Validation(
                "Rule order must be a finite number".to_string(),
            ));
        }
        if let Some(folder_id) = &rule.folder_id {
            let kind = rule.kind();
            if !folders.iter().any(|f| &f.id == folder_id && f.kind == kind) {
                return Err(CoreError::Validation(
                    "folderId must reference a folder of the rule's kind".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Return all descendant folder IDs below `folder_id` (`rule_folders.py:61-67`).
pub fn folder_descendants(folders: &[RuleFolder], folder_id: &str) -> HashSet<String> {
    let mut found = HashSet::new();
    let mut frontier = HashSet::new();
    frontier.insert(folder_id.to_string());
    while !frontier.is_empty() {
        let next: HashSet<String> = folders
            .iter()
            .filter(|f| f.parent_id.as_ref().is_some_and(|p| frontier.contains(p)))
            .map(|f| f.id.clone())
            .filter(|id| !found.contains(id))
            .collect();
        for id in &next {
            found.insert(id.clone());
        }
        frontier = next;
    }
    found
}

/// Sort rules in folder-tree order while keeping breakpoints and scripts in their own slots
/// (`rule_folders.py:70-95`). Unreachable rules in malformed/cyclic folder graphs are appended
/// deterministically in original order.
#[must_use]
pub fn ordered_rules(rules: &[Rule], folders: &[RuleFolder]) -> Vec<Rule> {
    #[derive(Clone)]
    enum Entry<'a> {
        Folder(&'a RuleFolder),
        Rule(usize, &'a Rule),
    }

    let folder_ids: HashSet<&str> = folders.iter().map(|f| f.id.as_str()).collect();
    let mut flattened: HashMap<&'static str, IntoIter<Rule>> = HashMap::new();

    for kind in ["breakpoints", "scripts"] {
        let mut children: HashMap<Option<&str>, Vec<(f64, u8, usize, Entry<'_>)>> = HashMap::new();
        for (idx, folder) in folders.iter().enumerate() {
            if folder.kind == kind {
                let order = folder
                    .order
                    .filter(|&o| valid_order(o))
                    .unwrap_or_else(|| (idx as f64) - (MAX_FOLDERS as f64) - 1.0);
                children
                    .entry(folder.parent_id.as_deref())
                    .or_default()
                    .push((order, 0, idx, Entry::Folder(folder)));
            }
        }
        for (idx, rule) in rules.iter().enumerate() {
            if rule.kind() == kind {
                let parent = rule
                    .folder_id
                    .as_deref()
                    .filter(|id| folder_ids.contains(id));
                let order = rule
                    .order
                    .filter(|&o| valid_order(o))
                    .unwrap_or_else(|| (idx as f64) + 1.0);
                children
                    .entry(parent)
                    .or_default()
                    .push((order, 1, idx, Entry::Rule(idx, rule)));
            }
        }

        fn walk<'a>(
            parent: Option<&'a str>,
            children: &HashMap<Option<&str>, Vec<(f64, u8, usize, Entry<'a>)>>,
            visited_folders: &mut HashSet<&'a str>,
            visited_rules: &mut HashSet<usize>,
            output: &mut Vec<Rule>,
        ) {
            if let Some(folder_id) = parent
                && !visited_folders.insert(folder_id)
            {
                return;
            }
            let Some(list) = children.get(&parent) else {
                return;
            };
            let mut sorted = list.clone();
            sorted.sort_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            for (_, _, _, entry) in sorted {
                match entry {
                    Entry::Rule(idx, r) => {
                        if visited_rules.insert(idx) {
                            output.push(r.clone());
                        }
                    }
                    Entry::Folder(f) => walk(
                        Some(f.id.as_str()),
                        children,
                        visited_folders,
                        visited_rules,
                        output,
                    ),
                }
            }
        }

        let mut output = Vec::new();
        let mut visited_folders = HashSet::new();
        let mut visited_rules = HashSet::new();
        walk(
            None,
            &children,
            &mut visited_folders,
            &mut visited_rules,
            &mut output,
        );
        for (idx, rule) in rules.iter().enumerate() {
            if rule.kind() == kind && visited_rules.insert(idx) {
                output.push(rule.clone());
            }
        }
        flattened.insert(kind, output.into_iter());
    }

    rules
        .iter()
        .map(|r| {
            flattened
                .get_mut(r.kind())
                .and_then(Iterator::next)
                .unwrap_or_else(|| r.clone())
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Traffic Rules & Tools (Map Local, Map Remote, Rewrite, Block, Network)
// ---------------------------------------------------------------------------

pub const MAX_TRAFFIC_RULES: usize = 100;
pub const MAX_LOCAL_BODY: usize = 32 * 1024 * 1024;
pub const MAX_REWRITE_BODY: usize = 8 * 1024 * 1024;
pub const RESERVED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
    "trailer",
];

pub(crate) fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_latin1_str(s: &str) -> bool {
    s.chars().all(|c| (c as u32) <= 0xff)
}

fn has_ctl_cr_lf_nul(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MapLocalRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub method: String,
    pub pattern: String,
    pub status_code: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub body_base64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_delays_ms: Option<Vec<u32>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MapLocalRuleSummary {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub method: String,
    pub pattern: String,
    pub status_code: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_delays_ms: Option<Vec<u32>>,
    pub body_size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HeaderOp {
    pub op: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MapRemoteRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub method: String,
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub scheme: String,
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_host: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_ops: Option<Vec<HeaderOp>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RewriteRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub method: String,
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_ops: Option<Vec<HeaderOp>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_find: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_replace: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BlockRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub method: String,
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub action: String,
    pub status_code: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NetworkConditioner {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub delay_ms: u32,
    #[serde(default)]
    pub download_kbps: u64,
    #[serde(default)]
    pub upload_kbps: u64,
    #[serde(default = "default_wildcard_pattern")]
    pub host_pattern: String,
    #[serde(default)]
    pub device_id: String,
}

fn default_wildcard_pattern() -> String {
    "*".to_string()
}

impl Default for NetworkConditioner {
    fn default() -> Self {
        Self {
            enabled: false,
            delay_ms: 0,
            download_kbps: 0,
            upload_kbps: 0,
            host_pattern: "*".to_string(),
            device_id: String::new(),
        }
    }
}

pub type NetworkProfile = NetworkConditioner;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TrafficRulesConfig {
    #[serde(default)]
    pub map_local_rules: Vec<MapLocalRule>,
    #[serde(default)]
    pub map_remote_rules: Vec<MapRemoteRule>,
    #[serde(default)]
    pub rewrite_rules: Vec<RewriteRule>,
    #[serde(default)]
    pub block_rules: Vec<BlockRule>,
    #[serde(default)]
    pub network: NetworkConditioner,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TrafficToolsSummary {
    pub map_local_rules: Vec<MapLocalRuleSummary>,
    pub map_remote_rules: Vec<MapRemoteRule>,
    pub rewrite_rules: Vec<RewriteRule>,
    pub block_rules: Vec<BlockRule>,
    pub network: NetworkConditioner,
}

impl TrafficRulesConfig {
    pub fn summary(&self) -> TrafficToolsSummary {
        let map_local_rules = self
            .map_local_rules
            .iter()
            .map(|r| {
                let pad = if r.body_base64.ends_with("==") {
                    2
                } else if r.body_base64.ends_with('=') {
                    1
                } else {
                    0
                };
                let body_size = (r.body_base64.len() * 3 / 4).saturating_sub(pad);
                MapLocalRuleSummary {
                    id: r.id.clone(),
                    name: r.name.clone(),
                    enabled: r.enabled,
                    method: r.method.clone(),
                    pattern: r.pattern.clone(),
                    status_code: r.status_code,
                    headers: r.headers.clone(),
                    file_name: r.file_name.clone(),
                    event_delays_ms: r.event_delays_ms.clone(),
                    body_size,
                }
            })
            .collect();
        TrafficToolsSummary {
            map_local_rules,
            map_remote_rules: self.map_remote_rules.clone(),
            rewrite_rules: self.rewrite_rules.clone(),
            block_rules: self.block_rules.clone(),
            network: self.network.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.map_local_rules.len() > MAX_TRAFFIC_RULES {
            return Err(CoreError::Validation(
                "Expected at most 100 Map Local rules".to_string(),
            ));
        }
        let mut ids = HashSet::new();
        let mut total_bytes = 0usize;
        for rule in &self.map_local_rules {
            if rule.id.is_empty() || rule.id.len() > 128 {
                return Err(CoreError::Validation("Invalid Map Local id".to_string()));
            }
            if rule.name.is_empty() || rule.name.chars().count() > 256 {
                return Err(CoreError::Validation("Invalid Map Local name".to_string()));
            }
            if rule.pattern.is_empty() || rule.pattern.chars().count() > 4096 {
                return Err(CoreError::Validation(
                    "Invalid Map Local pattern".to_string(),
                ));
            }
            if rule.method.is_empty() || rule.method.len() > 128 || !is_http_token(&rule.method) {
                return Err(CoreError::Validation(
                    "Invalid Map Local method".to_string(),
                ));
            }
            if let Some(fname) = &rule.file_name
                && fname.chars().count() > 255
            {
                return Err(CoreError::Validation(
                    "Invalid Map Local fileName".to_string(),
                ));
            }
            if !ids.insert(&rule.id) {
                return Err(CoreError::Validation(
                    "Map Local ids must be unique".to_string(),
                ));
            }
            if !(200..=599).contains(&rule.status_code) {
                return Err(CoreError::Validation(
                    "Invalid Map Local enabled or statusCode".to_string(),
                ));
            }
            if let Some(delays) = &rule.event_delays_ms
                && (delays.len() > 10000 || delays.iter().any(|&d| d > 60000))
            {
                return Err(CoreError::Validation(
                    "Invalid timed SSE event delays".to_string(),
                ));
            }
            if rule.headers.len() > 1000 {
                return Err(CoreError::Validation(
                    "Invalid Map Local headers".to_string(),
                ));
            }
            for (name, text) in &rule.headers {
                if !is_http_token(name) || has_ctl_cr_lf_nul(text) || !is_latin1_str(text) {
                    return Err(CoreError::Validation(
                        "Invalid Map Local header".to_string(),
                    ));
                }
            }
            if rule.body_base64.len() > (MAX_LOCAL_BODY + 2) / 3 * 4 {
                return Err(CoreError::Validation(
                    "Map Local body exceeds 32 MiB".to_string(),
                ));
            }
            let decoded = {
                use base64::Engine as _;
                STANDARD.decode(&rule.body_base64).map_err(|_| {
                    CoreError::Validation("Invalid Map Local bodyBase64".to_string())
                })?
            };
            total_bytes += decoded.len();
            if total_bytes > MAX_LOCAL_BODY {
                return Err(CoreError::Validation(
                    "Map Local bodies exceed 32 MiB total".to_string(),
                ));
            }
        }

        validate_traffic_common_list(&self.map_remote_rules, "Map Remote", |r| {
            (&r.id, &r.name, &r.pattern, &r.method, r.group.as_deref())
        })?;
        for r in &self.map_remote_rules {
            if !matches!(r.scheme.as_str(), "http" | "https") {
                return Err(CoreError::Validation(
                    "Invalid Map Remote scheme".to_string(),
                ));
            }
            if r.host.len() > 253 || !MAP_REMOTE_HOST_RE.is_match(&r.host) {
                return Err(CoreError::Validation("Invalid Map Remote host".to_string()));
            }
            validate_rule_path(r.path_from.as_deref(), "Map Remote", "pathFrom")?;
            validate_rule_path(r.path_to.as_deref(), "Map Remote", "pathTo")?;
            if r.path_to.as_deref().is_some_and(|s| !s.is_empty())
                && r.path_from.as_deref().unwrap_or("").is_empty()
            {
                return Err(CoreError::Validation(
                    "Map Remote pathTo requires pathFrom".to_string(),
                ));
            }
            if let Some(ops) = &r.header_ops {
                validate_header_ops(ops, "Map Remote")?;
            }
        }

        validate_traffic_common_list(&self.rewrite_rules, "Rewrite", |r| {
            (&r.id, &r.name, &r.pattern, &r.method, r.group.as_deref())
        })?;
        for r in &self.rewrite_rules {
            if !matches!(r.phase.as_str(), "request" | "response") {
                return Err(CoreError::Validation("Invalid Rewrite phase".to_string()));
            }
            if let Some(ops) = &r.header_ops {
                validate_header_ops(ops, "Rewrite")?;
            }
            let find = r.body_find.as_deref().unwrap_or("");
            let replace = r.body_replace.as_deref().unwrap_or("");
            if find.chars().count() > 4096 || find.contains('\0') {
                return Err(CoreError::Validation(
                    "Invalid Rewrite bodyFind".to_string(),
                ));
            }
            if replace.chars().count() > 65536 || replace.contains('\0') {
                return Err(CoreError::Validation(
                    "Invalid Rewrite bodyReplace".to_string(),
                ));
            }
            let code = r.status_code.unwrap_or(0);
            if code != 0 && !(200..=599).contains(&code) {
                return Err(CoreError::Validation(
                    "Invalid Rewrite statusCode".to_string(),
                ));
            }
            if r.phase == "request" && (code != 0 || !find.is_empty() || !replace.is_empty()) {
                return Err(CoreError::Validation(
                    "Request Rewrite rules support header operations only".to_string(),
                ));
            }
            if !replace.is_empty() && find.is_empty() {
                return Err(CoreError::Validation(
                    "Rewrite bodyReplace requires bodyFind".to_string(),
                ));
            }
            let has_ops = r.header_ops.as_ref().is_some_and(|ops| !ops.is_empty());
            if !has_ops && code == 0 && find.is_empty() {
                return Err(CoreError::Validation(
                    "Rewrite rule changes nothing".to_string(),
                ));
            }
        }

        validate_traffic_common_list(&self.block_rules, "Block", |r| {
            (&r.id, &r.name, &r.pattern, &r.method, r.group.as_deref())
        })?;
        for r in &self.block_rules {
            if !matches!(r.action.as_str(), "respond" | "close") {
                return Err(CoreError::Validation("Invalid Block action".to_string()));
            }
            if !(400..=599).contains(&r.status_code) {
                return Err(CoreError::Validation(
                    "Invalid Block statusCode".to_string(),
                ));
            }
            if let Some(body) = &r.body
                && body.chars().count() > 4096
            {
                return Err(CoreError::Validation("Invalid Block body".to_string()));
            }
        }

        let net = &self.network;
        if net.delay_ms > 60000 {
            return Err(CoreError::Validation(
                "delayMs must be 0..60000".to_string(),
            ));
        }
        if net.download_kbps > 10_000_000 {
            return Err(CoreError::Validation(
                "downloadKbps must be 0..10000000".to_string(),
            ));
        }
        if net.upload_kbps > 10_000_000 {
            return Err(CoreError::Validation(
                "uploadKbps must be 0..10000000".to_string(),
            ));
        }
        if net.host_pattern.is_empty()
            || net.host_pattern.chars().count() > 255
            || has_ctl_cr_lf_nul(&net.host_pattern)
        {
            return Err(CoreError::Validation("Invalid hostPattern".to_string()));
        }
        if net.device_id.chars().count() > 255 || has_ctl_cr_lf_nul(&net.device_id) {
            return Err(CoreError::Validation("Invalid deviceId".to_string()));
        }
        Ok(())
    }
}

fn validate_traffic_common_list<'a, T, F>(
    rules: &'a [T],
    label: &str,
    extract: F,
) -> Result<(), CoreError>
where
    F: Fn(&'a T) -> (&'a str, &'a str, &'a str, &'a str, Option<&'a str>),
{
    if rules.len() > MAX_TRAFFIC_RULES {
        return Err(CoreError::Validation(format!(
            "Expected at most {MAX_TRAFFIC_RULES} {label} rules"
        )));
    }
    let mut ids = HashSet::new();
    for rule in rules {
        let (id, name, pattern, method, group) = extract(rule);
        if id.is_empty() || id.len() > 128 {
            return Err(CoreError::Validation(format!("Invalid {label} id")));
        }
        if name.is_empty() || name.chars().count() > 256 {
            return Err(CoreError::Validation(format!("Invalid {label} name")));
        }
        if pattern.is_empty() || pattern.chars().count() > 4096 {
            return Err(CoreError::Validation(format!("Invalid {label} pattern")));
        }
        if method.is_empty() || method.len() > 128 || !is_http_token(method) {
            return Err(CoreError::Validation(format!("Invalid {label} method")));
        }
        if !ids.insert(id) {
            return Err(CoreError::Validation(format!("{label} ids must be unique")));
        }
        if let Some(g) = group
            && (g.chars().count() > 64 || has_ctl_cr_lf_nul(g))
        {
            return Err(CoreError::Validation(format!("Invalid {label} group")));
        }
    }
    Ok(())
}

fn validate_header_ops(ops: &[HeaderOp], label: &str) -> Result<(), CoreError> {
    if ops.len() > 50 {
        return Err(CoreError::Validation(format!("Invalid {label} headerOps")));
    }
    for op in ops {
        if !matches!(op.op.as_str(), "set" | "remove") {
            return Err(CoreError::Validation(format!(
                "Invalid {label} header operation"
            )));
        }
        if op.name.len() > 256
            || !is_http_token(&op.name)
            || RESERVED_HEADERS
                .iter()
                .any(|r| r.eq_ignore_ascii_case(&op.name))
        {
            return Err(CoreError::Validation(format!(
                "Invalid {label} header name"
            )));
        }
        if op.op == "set" && op.value.is_none() {
            return Err(CoreError::Validation(format!(
                "Invalid {label} header value"
            )));
        }
        if let Some(v) = &op.value
            && (v.chars().count() > 8192 || has_ctl_cr_lf_nul(v) || !is_latin1_str(v))
        {
            return Err(CoreError::Validation(format!(
                "Invalid {label} header value"
            )));
        }
    }
    Ok(())
}

fn validate_rule_path(path: Option<&str>, label: &str, key: &str) -> Result<(), CoreError> {
    let Some(text) = path else {
        return Ok(());
    };
    if text.chars().count() > 2048 || has_ctl_cr_lf_nul(text) {
        return Err(CoreError::Validation(format!("Invalid {label} {key}")));
    }
    if !text.is_empty()
        && (!text.starts_with('/')
            || text.contains('?')
            || text.contains('#')
            || text.chars().any(|c| (c as u32) <= 32 || c as u32 == 127))
    {
        return Err(CoreError::Validation(format!("Invalid {label} {key}")));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Settings & LAN models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    #[serde(default)]
    pub capture_paused: bool,
    #[serde(default = "default_true")]
    pub proxy_enabled: bool,
    #[serde(default = "default_proxy_port")]
    pub proxy_port: u16,
    #[serde(default = "default_listen_host")]
    pub listen_host: String,
    #[serde(default)]
    pub tls_domains: Vec<String>,
    #[serde(default)]
    pub lan_devices: Vec<String>,
    #[serde(default)]
    pub lan_device_approvals: BTreeMap<String, f64>,
    #[serde(default = "default_true")]
    pub lan_device_expiry: bool,
    #[serde(default)]
    pub lan_allowed_destinations: Vec<String>,
    #[serde(
        rename = "inspectedStorageMiB",
        alias = "inspectedStorageMib",
        default = "default_inspected_mib"
    )]
    pub inspected_storage_mib: u32,
    #[serde(default)]
    pub export_include_metadata: bool,
}

impl Settings {
    /// True when the proxy listens on every interface, so LAN devices can connect and the
    /// LAN-facing phone setup page may run.
    #[must_use]
    pub fn lan_access_enabled(&self) -> bool {
        self.listen_host == "0.0.0.0"
    }
}

fn default_true() -> bool {
    true
}
fn default_proxy_port() -> u16 {
    DEFAULT_PROXY_PORT
}
fn default_listen_host() -> String {
    "127.0.0.1".to_string()
}
fn default_inspected_mib() -> u32 {
    DEFAULT_INSPECTED_MIB
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            capture_paused: false,
            proxy_enabled: true,
            proxy_port: DEFAULT_PROXY_PORT,
            listen_host: default_listen_host(),
            tls_domains: Vec::new(),
            lan_devices: Vec::new(),
            lan_device_approvals: BTreeMap::new(),
            lan_device_expiry: true,
            lan_allowed_destinations: Vec::new(),
            inspected_storage_mib: DEFAULT_INSPECTED_MIB,
            export_include_metadata: false,
        }
    }
}

/// Partial update payload for `PUT /api/settings`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SettingsUpdate {
    pub capture_paused: Option<bool>,
    pub proxy_enabled: Option<bool>,
    pub running: Option<bool>,
    pub proxy_port: Option<u16>,
    pub listen_host: Option<String>,
    pub tls_domains: Option<Vec<String>>,
    pub mcp_tls_baseline: Option<Vec<String>>,
    pub lan_devices: Option<Vec<String>>,
    pub lan_device_expiry: Option<bool>,
    pub lan_allowed_destinations: Option<Vec<String>>,
    #[serde(rename = "inspectedStorageMiB")]
    pub inspected_storage_mib: Option<u32>,
    pub export_include_metadata: Option<bool>,
}

pub fn validate_tls_domains(domains: &[String]) -> Result<(), CoreError> {
    if domains.len() > 1000 {
        return Err(CoreError::Validation(
            "tlsDomains must contain domain wildcard patterns".to_string(),
        ));
    }
    for d in domains {
        if d.is_empty()
            || d.len() > 255
            || !d
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'*' | b'-' | b'_' | b':'))
        {
            return Err(CoreError::Validation(
                "tlsDomains must contain domain wildcard patterns".to_string(),
            ));
        }
    }
    Ok(())
}

/// LAN device approval record with 24h TTL (`lan_guard.py`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LanClientApproval {
    pub address: String,
    pub approved_at: f64,
}

/// Pending or denied LAN client request (`lanRequests` in `/api/state`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LanPendingRequest {
    pub address: String,
    pub first_seen: f64,
    pub last_seen: f64,
    pub attempts: u64,
    pub denied: bool,
}

/// LAN destination enforcement policy parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanDestinationPolicy {
    pub management_port: u16,
    pub proxy_port: u16,
    pub allowed_destinations: Vec<String>,
    /// Active phone setup-site port currently bound by Streamglass, if running.
    pub setup_port: Option<u16>,
}

// ---------------------------------------------------------------------------
// Pending Gates & Approvals
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingGate {
    pub token: String,
    pub record_id: String,
    pub stage: String,
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DecodedGateEdit {
    pub codec_id: String,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum GateResolution {
    Continue {
        #[serde(default)]
        value: Option<Value>,
        #[serde(default)]
        decoded: Option<DecodedGateEdit>,
        #[serde(default)]
        mcp: bool,
        #[serde(default)]
        approval: Option<String>,
    },
    Drop,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HmacApprovalStamp {
    pub kind: String,
    pub stamp: String,
    #[serde(flatten)]
    pub detail: Map<String, Value>,
}

// ---------------------------------------------------------------------------
// Archives & Workspaces
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSessionMeta {
    pub id: String,
    pub name: String,
    pub created_at: f64,
    pub record_count: usize,
    pub bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSessionRecordRow {
    pub id: Option<String>,
    pub url: Option<String>,
    pub method: Option<String>,
    pub status_code: Option<u16>,
    pub device: Option<String>,
    pub started_at: Option<f64>,
    pub ended_at: Option<f64>,
    pub duration_ms: Option<f64>,
    pub state: Option<String>,
    pub event_count: Option<u64>,
    pub error: Option<String>,
    pub interruption_reason: Option<String>,
    pub kind: Option<String>,
    pub is_encrypted: Option<bool>,
    pub ssl_inspected: Option<bool>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub application: Option<ApplicationInfo>,
    pub annotation: Option<CaptureAnnotation>,
    pub pinned: Option<bool>,
    #[serde(rename = "isSSE")]
    pub is_sse: Option<bool>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSessionDetail {
    #[serde(flatten)]
    pub meta: CaptureSessionMeta,
    pub records: Vec<CaptureSessionRecordRow>,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSessionArchiveHeader {
    pub format: String,
    pub version: u32,
    pub name: String,
    pub record_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CaptureSessionArchive {
    pub header: CaptureSessionArchiveHeader,
    pub records: Vec<CaptureRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExportAllArchive {
    pub format: String,
    pub version: u32,
    pub exported_at: String,
    pub record_count: usize,
    pub records: Vec<CaptureRecord>,
}

// ---------------------------------------------------------------------------
// Scenarios, Codecs, Custom Fields, Assertions, Views, Journeys, Workspace
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScenarioConfig {
    pub id: String,
    pub name: String,
    pub pattern: String,
    pub method: String,
    pub enabled: bool,
    pub action: String,
    #[serde(default = "default_event_count")]
    pub event_count: u64,
    #[serde(default = "default_delay_ms")]
    pub delay_ms: u32,
    #[serde(default = "default_scenario_status")]
    pub status_code: u16,
}

fn default_event_count() -> u64 {
    1
}
fn default_delay_ms() -> u32 {
    1000
}
fn default_scenario_status() -> u16 {
    503
}

pub fn validate_scenarios(rules: &[ScenarioConfig]) -> Result<Vec<ScenarioConfig>, CoreError> {
    if rules.len() > 100 {
        return Err(CoreError::Validation(
            "Expected at most 100 scenario rules".to_string(),
        ));
    }
    let mut ids = HashSet::new();
    for rule in rules {
        for (val, label) in [
            (&rule.id, "id"),
            (&rule.name, "name"),
            (&rule.pattern, "pattern"),
            (&rule.method, "method"),
        ] {
            if val.is_empty() || val.chars().count() > 4096 {
                return Err(CoreError::Validation(format!("Invalid scenario {label}")));
            }
        }
        if !ids.insert(&rule.id) {
            return Err(CoreError::Validation(
                "Scenario ids must be unique and enabled boolean".to_string(),
            ));
        }
        if !matches!(
            rule.action.as_str(),
            "context-only" | "disconnect-after" | "delay-events" | "http-error-once"
        ) {
            return Err(CoreError::Validation("Invalid scenario action".to_string()));
        }
        if rule.event_count > 1_000_000 {
            return Err(CoreError::Validation(
                "Invalid scenario eventCount".to_string(),
            ));
        }
        if rule.delay_ms > 60_000 {
            return Err(CoreError::Validation(
                "Invalid scenario delayMs".to_string(),
            ));
        }
        if !(400..=599).contains(&rule.status_code) {
            return Err(CoreError::Validation(
                "Invalid scenario statusCode".to_string(),
            ));
        }
    }
    Ok(rules.to_vec())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CodecProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub enabled: bool,
    pub pattern: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    pub kind: String,
    #[serde(default = "default_codec_compression")]
    pub compression: String,
    #[serde(default = "default_codec_key_format")]
    pub key_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_source: Option<String>,
    #[serde(default)]
    pub allow_editing: bool,
}

fn default_codec_compression() -> String {
    "none".to_string()
}
fn default_codec_key_format() -> String {
    "base64".to_string()
}

pub fn validate_codecs(profiles: &[CodecProfile]) -> Result<Vec<CodecProfile>, CoreError> {
    if profiles.len() > 100 {
        return Err(CoreError::Validation(
            "Expected at most 100 codecs".to_string(),
        ));
    }
    let mut ids = HashSet::new();
    for p in profiles {
        for (val, key) in [(&p.id, "id"), (&p.name, "name"), (&p.pattern, "pattern")] {
            if val.is_empty() || val.chars().count() > 4096 {
                return Err(CoreError::Validation(format!("Invalid codec {key}")));
            }
        }
        if !ids.insert(&p.id) {
            return Err(CoreError::Validation("Duplicate codec id".to_string()));
        }
        if !matches!(
            p.kind.as_str(),
            "base64" | "aes-cbc" | "aes-ctr" | "aes-gcm" | "custom-js"
        ) || !matches!(p.compression.as_str(), "none" | "gzip")
            || !matches!(p.key_format.as_str(), "base64" | "native64")
        {
            return Err(CoreError::Validation("Invalid codec format".to_string()));
        }
        for (opt, key) in [
            (&p.bundle_id, "bundleId"),
            (&p.decode_source, "decodeSource"),
            (&p.encode_source, "encodeSource"),
        ] {
            if let Some(s) = opt
                && s.chars().count() > 100_000
            {
                return Err(CoreError::Validation(format!("Invalid codec {key}")));
            }
        }
    }
    Ok(profiles.to_vec())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FieldLocation {
    pub pattern: String,
    pub method: String,
    pub source: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomFieldConfig {
    pub id: String,
    pub name: String,
    pub locations: Vec<FieldLocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssertionConfig {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub pattern: String,
    pub method: String,
    pub kind: String,
    pub path: String,
    pub source: String,
    pub event_name: String,
    pub timeout_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchCondition {
    pub joiner: String,
    pub scope: String,
    pub mode: String,
    pub filter: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SavedFilter {
    pub id: String,
    pub name: String,
    pub filter: String,
    pub scope: String,
    pub mode: String,
    pub protocols: Vec<String>,
    pub statuses: Vec<u8>,
    pub device: String,
    #[serde(default)]
    pub application: Option<String>,
    pub library: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<SearchCondition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_types: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JourneyGroup {
    pub paths: Vec<String>,
    pub headers: Vec<String>,
    pub inventory_path: String,
}

impl Default for JourneyGroup {
    fn default() -> Self {
        Self {
            paths: vec![
                "$.context.searchId".to_string(),
                "$.searchId".to_string(),
                "$.data.searchId".to_string(),
            ],
            headers: vec!["x-request-id".to_string(), "x-correlation-id".to_string()],
            inventory_path: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProductivityConfig {
    pub journey: JourneyGroup,
    #[serde(default)]
    pub fields: Vec<CustomFieldConfig>,
    #[serde(default)]
    pub assertions: Vec<AssertionConfig>,
    #[serde(default)]
    pub views: Vec<SavedFilter>,
}

/// Validate JSONPath syntax used by productivity journeys, fields, and assertions
/// (`productivity.py:21-45`).
pub fn validate_json_path(path: &str) -> Result<(), CoreError> {
    if path.chars().count() > 512 || !path.starts_with('$') {
        return Err(CoreError::Validation(
            "JSONPath must start with $ and contain at most 512 characters".to_string(),
        ));
    }
    let mut pos = 1usize;
    let mut steps = 0usize;
    while pos < path.len() {
        let Some(m) = JSON_PATH_STEP_RE.find(&path[pos..]) else {
            return Err(CoreError::Validation(
                "Use JSONPath fields, quoted keys, array indexes, and [*]; filters and recursive \
                 descent are unsupported"
                    .to_string(),
            ));
        };
        steps += 1;
        if steps > 32 {
            return Err(CoreError::Validation(
                "JSONPath has more than 32 steps".to_string(),
            ));
        }
        pos += m.end();
    }
    Ok(())
}

impl ProductivityConfig {
    /// Migrate legacy `watches` and flat fields before deserializing (`productivity.py:78-93`).
    pub fn from_legacy_value(mut value: Value) -> Result<Self, CoreError> {
        if let Some(obj) = value.as_object_mut() {
            if !obj.contains_key("fields")
                && let Some(watches) = obj.remove("watches")
            {
                let migrated = match watches {
                    Value::Array(arr) => Value::Array(
                        arr.into_iter()
                            .map(|item| match item {
                                Value::Object(mut m) => {
                                    m.insert("pattern".to_string(), Value::String("*".to_string()));
                                    m.insert("method".to_string(), Value::String("*".to_string()));
                                    Value::Object(m)
                                }
                                other => other,
                            })
                            .collect(),
                    ),
                    other => other,
                };
                obj.insert("fields".to_string(), migrated);
            }
            if let Some(Value::Array(fields)) = obj.get_mut("fields") {
                for field in fields.iter_mut() {
                    if let Some(fobj) = field.as_object_mut()
                        && !fobj.contains_key("locations")
                    {
                        let loc_keys = ["pattern", "method", "source", "path"];
                        if loc_keys.iter().any(|k| fobj.contains_key(*k)) {
                            let mut loc = Map::new();
                            for k in loc_keys {
                                if let Some(v) = fobj.remove(k) {
                                    loc.insert(k.to_string(), v);
                                }
                            }
                            fobj.insert(
                                "locations".to_string(),
                                Value::Array(vec![Value::Object(loc)]),
                            );
                        }
                    }
                }
            }
        }
        serde_json::from_value(value)
            .map_err(|e| CoreError::Validation(format!("Invalid productivity config: {e}")))
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.journey.paths.len() > 10 {
            return Err(CoreError::Validation(
                "Use at most 10 journey JSONPaths".to_string(),
            ));
        }
        for p in &self.journey.paths {
            validate_json_path(p)?;
        }
        if self.journey.headers.len() > 10 {
            return Err(CoreError::Validation(
                "Use at most 10 correlation headers".to_string(),
            ));
        }
        for h in &self.journey.headers {
            if h.len() > 128 || !is_http_token(h) {
                return Err(CoreError::Validation("Invalid journey header".to_string()));
            }
        }
        if !self.journey.inventory_path.is_empty() {
            validate_json_path(&self.journey.inventory_path)?;
        }

        if self.fields.len() > 50 {
            return Err(CoreError::Validation(
                "Expected at most 50 fields".to_string(),
            ));
        }
        let mut field_ids = HashSet::new();
        for f in &self.fields {
            validate_nonempty_text(&f.id, "id", 128)?;
            validate_nonempty_text(&f.name, "name", 100)?;
            if !field_ids.insert(&f.id) {
                return Err(CoreError::Validation("IDs must be unique".to_string()));
            }
            if let Some(script) = &f.script
                && script.chars().count() > 16384
            {
                return Err(CoreError::Validation(
                    "Invalid custom field script".to_string(),
                ));
            }
            if f.locations.is_empty() || f.locations.len() > 10 {
                return Err(CoreError::Validation(
                    "Use 1 to 10 locations per field".to_string(),
                ));
            }
            for loc in &f.locations {
                validate_nonempty_text(&loc.pattern, "URL wildcard", 4096)?;
                validate_nonempty_text(&loc.method, "method", 64)?;
                if loc.method != "*" && (!is_http_token(&loc.method) || loc.method.len() > 128) {
                    return Err(CoreError::Validation("Invalid method".to_string()));
                }
                if !matches!(
                    loc.source.as_str(),
                    "request" | "response" | "event" | "requestHeader" | "responseHeader"
                ) {
                    return Err(CoreError::Validation("Invalid field source".to_string()));
                }
                if loc.source.ends_with("Header") {
                    if loc.path.len() > 128 || !is_http_token(&loc.path) {
                        return Err(CoreError::Validation("Invalid header name".to_string()));
                    }
                } else {
                    validate_json_path(&loc.path)?;
                }
            }
        }

        if self.assertions.len() > 50 {
            return Err(CoreError::Validation(
                "Expected at most 50 assertions".to_string(),
            ));
        }
        let mut assertion_ids = HashSet::new();
        for a in &self.assertions {
            validate_nonempty_text(&a.id, "id", 128)?;
            validate_nonempty_text(&a.name, "name", 100)?;
            if !assertion_ids.insert(&a.id) {
                return Err(CoreError::Validation("IDs must be unique".to_string()));
            }
            if !matches!(a.source.as_str(), "request" | "response" | "event") {
                return Err(CoreError::Validation("Invalid content source".to_string()));
            }
            if a.kind == "required-field" {
                validate_json_path(&a.path)?;
            } else if a.path.chars().count() > 512 {
                return Err(CoreError::Validation("Invalid path".to_string()));
            }
            if !matches!(
                a.kind.as_str(),
                "first-data" | "required-field" | "duplicate-event-id" | "terminal-event"
            ) {
                return Err(CoreError::Validation("Invalid assertion".to_string()));
            }
            validate_nonempty_text(&a.pattern, "URL wildcard", 4096)?;
            validate_nonempty_text(&a.method, "method", 64)?;
            if a.event_name.chars().count() > 128 {
                return Err(CoreError::Validation("Invalid event name".to_string()));
            }
            if matches!(a.kind.as_str(), "first-data" | "terminal-event") && a.event_name.is_empty()
            {
                return Err(CoreError::Validation(
                    "This assertion needs an event name".to_string(),
                ));
            }
            if !(1..=3_600_000).contains(&a.timeout_ms) {
                return Err(CoreError::Validation(
                    "Assertion timeout must be 1..3,600,000 ms".to_string(),
                ));
            }
        }

        if self.views.len() > 50 {
            return Err(CoreError::Validation(
                "Expected at most 50 views".to_string(),
            ));
        }
        let mut view_ids = HashSet::new();
        for v in &self.views {
            validate_nonempty_text(&v.id, "id", 128)?;
            validate_nonempty_text(&v.name, "name", 100)?;
            if !view_ids.insert(&v.id) {
                return Err(CoreError::Validation("IDs must be unique".to_string()));
            }
            if v.filter.chars().count() > 1024 {
                return Err(CoreError::Validation("Invalid filter".to_string()));
            }
            validate_nonempty_text(&v.device, "device", 256)?;
            if let Some(app) = &v.application {
                validate_nonempty_text(app, "application", 1024)?;
            }
            if !is_valid_scope(&v.scope)
                || !is_valid_mode(&v.mode)
                || !matches!(v.library.as_str(), "all" | "sse" | "pinned" | "saved")
            {
                return Err(CoreError::Validation("Invalid saved search".to_string()));
            }
            if let Some(conds) = &v.conditions {
                if conds.len() > 7 {
                    return Err(CoreError::Validation(
                        "Invalid extra search conditions".to_string(),
                    ));
                }
                for c in conds {
                    if !matches!(c.joiner.as_str(), "and" | "or")
                        || !is_valid_scope(&c.scope)
                        || !is_valid_mode(&c.mode)
                    {
                        return Err(CoreError::Validation(
                            "Invalid extra search condition".to_string(),
                        ));
                    }
                    if c.filter.chars().count() > 1024 {
                        return Err(CoreError::Validation("Invalid filter".to_string()));
                    }
                }
            }
            if v.protocols.len() > 3
                || v.protocols
                    .iter()
                    .any(|p| !matches!(p.as_str(), "HTTP" | "HTTPS" | "SSE"))
            {
                return Err(CoreError::Validation(
                    "Invalid protocol filters".to_string(),
                ));
            }
            if let Some(types) = &v.content_types
                && (types.len() > 8
                    || types.iter().any(|k| {
                        !matches!(
                            k.as_str(),
                            "json" | "form" | "xml" | "js" | "css" | "document" | "media" | "other"
                        )
                    }))
            {
                return Err(CoreError::Validation(
                    "Invalid content type filters".to_string(),
                ));
            }
            if v.statuses.len() > 5 || v.statuses.iter().any(|&s| !(1..=5).contains(&s)) {
                return Err(CoreError::Validation("Invalid status filters".to_string()));
            }
        }

        Ok(())
    }
}

fn validate_nonempty_text(s: &str, name: &str, max: usize) -> Result<(), CoreError> {
    if s.chars().count() > max || s.trim().is_empty() {
        return Err(CoreError::Validation(format!("Invalid {name}")));
    }
    Ok(())
}

fn is_valid_scope(s: &str) -> bool {
    matches!(s, "url" | "request" | "response" | "event")
}

fn is_valid_mode(s: &str) -> bool {
    matches!(
        s,
        "contains" | "not_contains" | "equals" | "starts_with" | "ends_with" | "wildcard"
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScenariosSection {
    #[serde(default)]
    pub rules: Vec<ScenarioConfig>,
}

/// Complete portable workspace configuration (`GET/PUT /api/workspace-config`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceSnapshot {
    pub tls_domains: Vec<String>,
    pub rules: Vec<Rule>,
    pub folders: Vec<RuleFolder>,
    pub traffic_tools: TrafficRulesConfig,
    pub scenarios: ScenariosSection,
    pub codecs: Vec<CodecProfile>,
    #[serde(default)]
    pub productivity: ProductivityConfig,
}

impl WorkspaceSnapshot {
    /// Validate every section atomically before applying (`api.py:242-261`).
    pub fn validate(&mut self) -> Result<(), CoreError> {
        validate_tls_domains(&self.tls_domains)?;
        self.folders = validate_folders(std::mem::take(&mut self.folders))?;
        validate_rules(&self.rules, &self.folders)?;
        self.codecs = validate_codecs(&self.codecs)?;
        self.traffic_tools.validate()?;
        self.scenarios.rules = validate_scenarios(&self.scenarios.rules)?;
        self.productivity.validate()?;
        Ok(())
    }
}

/// Helper to generate a new UUIDv4 string.
pub fn new_uuid() -> String {
    Uuid::new_v4().to_string()
}

// ---------------------------------------------------------------------------
// Extension traits (implemented by streamglass-scripts & streamglass-platform)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptExecutionRequest {
    pub source: String,
    pub hook: String,
    pub flow_id: String,
    pub url: String,
    pub request: Value,
    pub response: Option<Value>,
    pub stage_key: String,
    pub stage_value: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptExecutionResult {
    pub value: Value,
    pub logs: Vec<Value>,
}

/// Trait implemented by `streamglass-scripts` to execute QuickJS request/response/event/codec
/// hooks.
pub trait ScriptExecutor: Send + Sync {
    fn execute(&self, request: ScriptExecutionRequest) -> Result<ScriptExecutionResult, CoreError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomFieldScriptRequest {
    pub source: String,
    pub values: Vec<String>,
    pub name: String,
    pub url: String,
    pub method: String,
}

/// Trait implemented by `streamglass-scripts` to execute `onCustomField` scripts.
pub trait CustomFieldScriptRunner: Send + Sync {
    fn evaluate_custom_field(
        &self,
        request: CustomFieldScriptRequest,
    ) -> Result<Vec<Value>, CoreError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppAttributionResult {
    pub client_is_local: Option<bool>,
    pub application: Option<ApplicationInfo>,
    pub device: DeviceIdentity,
}

/// Trait implemented by `streamglass-platform` to resolve loopback socket ownership & icons.
pub trait AppAttributionResolver: Send + Sync {
    /// Whether this address can identify a process on the host.
    fn can_attribute_client(&self, _client_host: &str) -> bool {
        true
    }

    fn resolve_client(
        &self,
        client_host: &str,
        client_port: u16,
        proxy_port: u16,
    ) -> Option<AppAttributionResult>;

    fn resolve_icon(&self, app_id: &str) -> Option<String>;
}

#[cfg(test)]
mod storage_payload_tests {
    use super::*;

    /// The previous implementation: serialize everything, then replace `events` with `[]`.
    fn reference_payload(record: &CaptureRecord) -> String {
        let mut val = serde_json::to_value(record).unwrap();
        val.as_object_mut()
            .unwrap()
            .insert("events".to_string(), Value::Array(Vec::new()));
        serde_json::to_string(&val).unwrap()
    }

    fn event(n: u64) -> SseEvent {
        serde_json::from_value(serde_json::json!({
            "event": "message", "data": format!("{{\"n\":{n}}}"), "raw": format!("data: {n}\n\n"),
            "dispatch": true, "sequence": n
        }))
        .unwrap()
    }

    #[test]
    fn storage_payload_matches_full_serialization_with_events_emptied() {
        let mut extra = Map::new();
        extra.insert(
            "futureField".to_string(),
            serde_json::json!({"keep": [1, 2.5, "x"]}),
        );
        let base = CaptureRecord {
            id: "r1".into(),
            kind: "request".into(),
            method: "GET".into(),
            url: "https://api.example.test/sse?q=1".into(),
            started_at: 1_700_000_000.125,
            ended_at: Some(1_700_000_001.5),
            state: "streaming".into(),
            is_sse: Some(true),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![("content-type".into(), "text/event-stream".into())],
                body: "ünïcode \"quoted\" \n body".into(),
                ..Default::default()
            }),
            extra,
            ..Default::default()
        };
        for count in [0_u64, 1, 3, 250] {
            let mut record = base.clone();
            record.events = (1..=count).map(event).collect();
            record.event_count = count;
            assert_eq!(
                record.storage_payload_json().unwrap(),
                reference_payload(&record),
                "{count} events"
            );
        }
        let minimal = CaptureRecord {
            id: "m".into(),
            state: "complete".into(),
            ..Default::default()
        };
        assert_eq!(
            minimal.storage_payload_json().unwrap(),
            reference_payload(&minimal)
        );
    }

    #[test]
    fn events_still_serialize_outside_storage_payload() {
        let record = CaptureRecord {
            id: "e".into(),
            state: "complete".into(),
            events: vec![event(1), event(2)],
            ..Default::default()
        };
        let _ = record.storage_payload_json().unwrap();
        let full = serde_json::to_value(&record).unwrap();
        assert_eq!(
            full["events"].as_array().unwrap().len(),
            2,
            "API and export JSON keep events"
        );
        let roundtrip: CaptureRecord = serde_json::from_value(full).unwrap();
        assert_eq!(roundtrip.events, record.events);
    }
}
