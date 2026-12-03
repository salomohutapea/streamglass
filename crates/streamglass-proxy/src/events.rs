//! Shared proxy broadcast events and lifecycle summary types consumed by
//! `streamglass-api` (`/api/ws`) and `streamglass-ui`.

use serde::{Deserialize, Serialize};
use streamglass_core::PendingGate;

/// Real-time proxy and engine event emitted over `tokio::sync::broadcast::Sender<ProxyEvent>`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ProxyEvent {
    /// Engine state revision changed.
    StateChanged { revision: u64 },
    /// A capture record was created or updated.
    RecordUpdated { id: String, state: String },
    /// A breakpoint gate opened and awaits user resolution.
    GateOpened { gate: PendingGate },
    /// A breakpoint gate was resolved or cancelled.
    GateResolved { token: String, record_id: String },
    /// An SSE event was appended to a streaming capture record.
    SseEvent { record_id: String, sequence: u64 },
    /// Proxy listener running status or error changed.
    ProxyStatusChanged { running: bool, error: String },
    /// A repeat replay job changed state or recorded an iteration.
    ReplayJobUpdated { job_id: String, state: String },
}

/// Summary returned by `ProxyRuntime::wake()` (`POST /api/wake`).
#[must_use]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WakeResult {
    /// Number of non-gated client connections closed.
    pub closed_connections: usize,
    /// Whether the proxy listener had to be restarted.
    pub restarted_listener: bool,
}
