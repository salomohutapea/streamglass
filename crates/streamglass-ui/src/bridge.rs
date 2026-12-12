//! The UI to engine boundary.
//!
//! `streamglass-app` implements [`UiBackendBridge`] directly over the in-process
//! `streamglass-core` / `-proxy` / `-platform` / `-mcp` engine (no loopback HTTP, no JSON
//! round trips). Headless UI tests use [`MockBridge`].
//!
//! Threading contract:
//! - Every method is synchronous and may be called from any thread (`Send + Sync`).
//! - GPUI views call cheap reads (`snapshot`, `get_record_detail`) inline and wrap anything that
//!   can block (exports, replay, device actions, session I/O) in `cx.background_spawn`.
//! - The engine pushes changes through the [`UiEventSink`] handed to [`UiBackendBridge::subscribe`];
//!   the GPUI side drains the matching [`UiEventReceiver`] on its foreground executor.
//!   No tokio runtime is ever required inside GPUI views.
//!
//! Security contract (`AGENTS.md`): validation, persistence and approvals live in the engine.
//! The UI never re-implements rule validation, and the inspector only uses read methods.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use streamglass_core::{
    BodySide, CaptureAnnotation, CaptureRecord, CaptureSessionMeta, CodecDecodeResult,
    CodecProfile, FolderMutation, GateResolution, HttpMessage, LanPendingRequest,
    MAX_RULE_BUNDLE_FILES, MAX_RULES, PendingGate, ProductivityConfig, RULE_BUNDLE_FORMAT,
    RULE_BUNDLE_VERSION, Rule, RuleFolder, RuleImportSummary, SavedFilter, ScenarioConfig,
    SearchCondition, SettingsUpdate, SseEvent, StateRow, TrafficRulesConfig, TrafficToolsSummary,
};
use streamglass_platform::device_control::ProfileSample;
use streamglass_platform::device_control::{
    ActionOutcome, ActivityEntry, DeviceAction, DeviceApp, DeviceCatalog, DeviceMedia,
    FileContents, FileEntry, InputCommand, InputSupport, LogBatch, LogLine, LogQuery, StoragePath,
    ViewTree,
};
use streamglass_platform::device_setup::DeviceInventory;
use streamglass_platform::devices::QuitPrepareResult;
use streamglass_platform::tooling::{InstallOutcome, InstallPlan, Tool, ToolReport, ToolState};
use streamglass_platform::updater::UpdateInfo;
use streamglass_platform::workspaces::WorkspaceList;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Error returned by [`UiBackendBridge`] operations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[must_use]
pub enum BridgeError {
    /// Engine not reachable (the "Disconnected" state).
    Unavailable(String),
    /// Engine validation rejected the input; message is user-facing.
    Validation(String),
    /// Revision conflict (stale rules/tools/productivity save).
    Conflict(String),
    /// Requested entity does not exist.
    NotFound(String),
    /// Approval denied or an operation the current state forbids.
    Denied(String),
    /// Filesystem or transport I/O error.
    Io(String),
    /// Unexpected internal failure.
    Internal(String),
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(m)
            | Self::Validation(m)
            | Self::Conflict(m)
            | Self::NotFound(m)
            | Self::Denied(m)
            | Self::Io(m)
            | Self::Internal(m) => f.write_str(m),
        }
    }
}

impl StdError for BridgeError {}

/// Convenience result alias for [`UiBackendBridge`] calls.
pub type BridgeResult<T> = Result<T, BridgeError>;

// ---------------------------------------------------------------------------
// Snapshot & DTOs
// ---------------------------------------------------------------------------

pub use streamglass_core::SettingsSnapshot;

mod serde_arc {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(
        val: &Arc<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        val.as_ref().serialize(serializer)
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<T>, D::Error> {
        T::deserialize(deserializer).map(Arc::new)
    }
}

mod serde_arc_rows {
    use std::sync::Arc;

    use serde::ser::SerializeSeq;
    use serde::{Deserialize, Deserializer, Serializer};
    use streamglass_core::StateRow;

    pub fn serialize<S: Serializer>(
        val: &Arc<Vec<Arc<StateRow>>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(val.len()))?;
        for row in val.iter() {
            seq.serialize_element(row.as_ref())?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<Vec<Arc<StateRow>>>, D::Error> {
        let rows = Vec::<StateRow>::deserialize(deserializer)?;
        Ok(Arc::new(rows.into_iter().map(Arc::new).collect()))
    }
}

/// Wrap owned `StateRow` values into the shared snapshot representation.
pub fn shared_rows(rows: impl IntoIterator<Item = StateRow>) -> Arc<Vec<Arc<StateRow>>> {
    Arc::new(rows.into_iter().map(Arc::new).collect())
}

/// `/api/state` `productivity` summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProductivitySummary {
    pub revision: u64,
    pub fields: usize,
    pub assertions: usize,
    pub replay_running: bool,
}

/// Everything the workbench renders, equivalent to the renderer's `Snapshot`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineSnapshot {
    /// Engine process-lifetime revision (bumps on every change).
    pub revision: u64,
    pub instance: String,
    #[serde(with = "serde_arc")]
    pub settings: Arc<SettingsSnapshot>,
    /// Newest first (engine order).
    #[serde(with = "serde_arc_rows")]
    pub records: Arc<Vec<Arc<StateRow>>>,
    /// Application icons keyed by application id (sent once instead of per row).
    #[serde(with = "serde_arc")]
    pub app_icons: Arc<HashMap<String, String>>,
    pub lan_requests: Vec<LanPendingRequest>,
    pub lan_device_ttl_seconds: u64,
    pub lan_addresses: Vec<String>,
    #[serde(with = "serde_arc")]
    pub rules: Arc<Vec<Rule>>,
    pub rules_revision: u64,
    #[serde(with = "serde_arc")]
    pub folders: Arc<Vec<RuleFolder>>,
    #[serde(with = "serde_arc")]
    pub traffic_tools: Arc<TrafficToolsSummary>,
    pub traffic_tools_revision: u64,
    pub pending: Vec<PendingGate>,
    pub productivity: ProductivitySummary,
    #[serde(with = "serde_arc")]
    pub scenarios: Arc<Vec<ScenarioConfig>>,
    #[serde(with = "serde_arc")]
    pub saved_filters: Arc<Vec<SavedFilter>>,
}

impl Default for EngineSnapshot {
    fn default() -> Self {
        Self {
            revision: 0,
            instance: String::new(),
            settings: Arc::new(SettingsSnapshot::default()),
            records: Arc::new(Vec::new()),
            app_icons: Arc::new(HashMap::new()),
            lan_requests: Vec::new(),
            lan_device_ttl_seconds: 0,
            lan_addresses: Vec::new(),
            rules: Arc::new(Vec::new()),
            rules_revision: 0,
            folders: Arc::new(Vec::new()),
            traffic_tools: Arc::new(TrafficRulesConfig::default().summary()),
            traffic_tools_revision: 0,
            pending: Vec::new(),
            productivity: ProductivitySummary::default(),
            scenarios: Arc::new(Vec::new()),
            saved_filters: Arc::new(Vec::new()),
        }
    }
}

/// Which rule set a rules window edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleKind {
    Breakpoints,
    Scripts,
}

/// Content search request (`GET /api/search` + compound conditions).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchRequest {
    /// `url | request | response | event`.
    pub scope: String,
    /// `contains | not_contains | equals | starts_with | ends_with | wildcard`.
    pub mode: String,
    pub query: String,
    pub conditions: Vec<SearchCondition>,
}

/// Content search result returned by [`UiBackendBridge::search`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResponse {
    pub ids: Vec<String>,
    pub warning: Option<String>,
}

/// Single-record export formats (context menu, inspector Export menu, File > Export Selected).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExportKind {
    Curl,
    Request,
    Response,
    SseEvents,
    /// Redacted share export (Tools > Share).
    Redacted,
    /// Map Local fixture ("Save as mock...").
    Fixture,
}

impl ExportKind {
    /// Engine format name for the formats a bundle can hold (`None` for Redacted / Fixture).
    #[must_use]
    pub fn bundle_format(self) -> Option<&'static str> {
        match self {
            Self::Curl => Some("curl"),
            Self::Request => Some("request"),
            Self::Response => Some("response"),
            Self::SseEvents => Some("events"),
            Self::Redacted | Self::Fixture => None,
        }
    }
}

/// File content produced by the engine; the UI chooses the path with `cx.prompt_for_new_path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportPayload {
    pub suggested_name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Agent (MCP) server status for Settings > Agent (MCP).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatus {
    pub enabled: bool,
    pub running: bool,
    pub url: String,
    /// Masked bearer token for display; `mcp_copy_config` returns the real config text.
    pub token_masked: String,
    pub warning: Option<String>,
    /// "Previous redirect approvals".
    pub redirect_approvals: Vec<String>,
}

/// MCP approval categories (`SecurityPrompts.tsx` `kindLabels`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalKind {
    Send,
    Redirect,
    Response,
    Unlock,
    Script,
    Workspace,
    Device,
    #[serde(other)]
    Other,
}

impl ApprovalKind {
    /// Human-readable description of the requested capability.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Send => "Sends a request",
            Self::Redirect => "Redirects traffic",
            Self::Response => "Changes responses",
            Self::Unlock => "Unlocks HTTPS sites",
            Self::Script => "Runs JavaScript",
            Self::Workspace => "Replaces configuration",
            Self::Device => "Controls a device",
            Self::Other => "Needs approval",
        }
    }
}

/// A pending AI-agent (MCP) approval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    pub id: String,
    pub kind: ApprovalKind,
    pub title: String,
    /// Ordered label -> value detail rows (multi-line values render mono pre-wrap).
    pub details: Vec<(String, String)>,
    pub source: Option<String>,
    /// Epoch ms when the request auto-denies.
    pub expires_at_ms: i64,
}

/// User decision for a pending MCP or LAN prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Allow,
    Deny,
}

/// Application version metadata for the About window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AboutInfo {
    pub version: String,
}

/// Device-setup pages (Connect a Device window).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SetupPage {
    Mac,
    IosDevice,
    IosSimulator,
    AndroidDevice,
    AndroidEmulator,
}

/// Settings window sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SettingsSection {
    #[default]
    Proxy,
    Tls,
    Storage,
    Export,
    Agent,
    Appearance,
}

/// Tools window tools (`LabPanel.tsx` groups Traffic, Daily work, Testing, Setup).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToolId {
    MapLocal,
    MapRemote,
    Rewrite,
    Block,
    NetworkConditioner,
    Sessions,
    Journeys,
    CustomFields,
    Assertions,
    Repeat,
    SavedFilters,
    Notes,
    Compare,
    Replay,
    Scenarios,
    CreateMock,
    Share,
    Workspaces,
    Codecs,
}

impl ToolId {
    /// Every tool in Tools-sidebar order.
    pub const ALL: [ToolId; 19] = [
        Self::MapLocal,
        Self::MapRemote,
        Self::Rewrite,
        Self::Block,
        Self::NetworkConditioner,
        Self::Sessions,
        Self::Journeys,
        Self::CustomFields,
        Self::Assertions,
        Self::Repeat,
        Self::SavedFilters,
        Self::Notes,
        Self::Compare,
        Self::Replay,
        Self::Scenarios,
        Self::CreateMock,
        Self::Share,
        Self::Workspaces,
        Self::Codecs,
    ];

    /// Human-readable display label for the tool.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::MapLocal => "Map Local",
            Self::MapRemote => "Map Remote",
            Self::Rewrite => "Rewrite",
            Self::Block => "Block",
            Self::NetworkConditioner => "Network Conditioner",
            Self::Sessions => "Sessions",
            Self::Journeys => "Journeys",
            Self::CustomFields => "Custom Fields",
            Self::Assertions => "Assertions",
            Self::Repeat => "Repeat",
            Self::SavedFilters => "Saved filters",
            Self::Notes => "Notes",
            Self::Compare => "Compare",
            Self::Replay => "Replay",
            Self::Scenarios => "Scenarios",
            Self::CreateMock => "Create mock",
            Self::Share => "Share",
            Self::Workspaces => "Workspaces",
            Self::Codecs => "Codecs",
        }
    }

    /// Tools sidebar group heading.
    #[must_use]
    pub fn group(self) -> &'static str {
        match self {
            Self::MapLocal
            | Self::MapRemote
            | Self::Rewrite
            | Self::Block
            | Self::NetworkConditioner => "Traffic",
            Self::Sessions
            | Self::Journeys
            | Self::CustomFields
            | Self::Assertions
            | Self::Repeat
            | Self::SavedFilters
            | Self::Notes => "Daily work",
            Self::Compare | Self::Replay | Self::Scenarios | Self::CreateMock | Self::Share => {
                "Testing"
            }
            Self::Workspaces | Self::Codecs => "Setup",
        }
    }
}

/// Request to show a utility window (from the engine, MCP, a menu or another window).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "window", rename_all = "camelCase")]
pub enum UtilityWindowRoute {
    Breakpoints {
        record_id: Option<String>,
    },
    Scripts {
        record_id: Option<String>,
    },
    /// Live Breakpoints window. `automatic` arrivals (new gates) must not steal focus.
    Paused {
        token: Option<String>,
        automatic: bool,
    },
    Tools {
        tool: Option<ToolId>,
        record_id: Option<String>,
    },
    Settings {
        section: Option<SettingsSection>,
    },
    ConnectDevice {
        page: Option<SetupPage>,
    },
    About,
    DetachedInspector {
        record_id: String,
    },
}

/// Icon variant shown on a toast notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ToastIcon {
    Deleted,
    Copied,
    #[default]
    Shield,
}

/// A transient toast (bottom-right, 5s, held while hovered).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Toast {
    pub message: String,
    pub icon: ToastIcon,
    /// Optional action label, e.g. "Undo".
    pub action: Option<String>,
}

impl Toast {
    /// Icon rule from `style.css:176-179`: "...deleted" -> trash, "Copied..." -> check, else
    /// shield.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        let message = message.into();
        let icon = if message.ends_with("deleted") {
            ToastIcon::Deleted
        } else if message.starts_with("Copied") {
            ToastIcon::Copied
        } else {
            ToastIcon::Shield
        };
        Self {
            message,
            icon,
            action: None,
        }
    }

    /// Attach an interactive action label (such as `"Undo"`) to this toast.
    #[must_use]
    pub fn with_action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }
}

/// Engine -> UI push events.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// Full state refresh (rows, settings, rules, pending, productivity).
    StateUpdated(Box<EngineSnapshot>),
    /// A single record changed (e.g. finished, pinned, annotated); detail views refetch.
    RecordUpdated {
        record_id: String,
        revision: u64,
    },
    /// New SSE events appended to a live record (inspector Events tab / timeline).
    SseEventsAppended {
        record_id: String,
        event_count: u64,
    },
    PendingGatesChanged(Vec<PendingGate>),
    /// MCP approval list changed (may be empty).
    ApprovalRequested(Vec<ApprovalRequest>),
    DeviceStatusChanged(Box<DeviceInventory>),
    McpStatusChanged(McpStatus),
    UpdateAvailable(Option<UpdateInfo>),
    UtilityWindowRoute(UtilityWindowRoute),
    Toast(Toast),
    ConnectionLost(String),
    ConnectionRestored,
}

// ---------------------------------------------------------------------------
// Channel
// ---------------------------------------------------------------------------

/// Wake-up state shared by every sink and the receiver: lets the foreground pump sleep until the
/// engine pushes something instead of polling on a timer.
#[derive(Debug, Default)]
struct WakeState {
    /// Set by senders (and by the last sender dropping); cleared when the waiter observes it.
    pending: AtomicBool,
    /// Live [`UiEventSink`] handles; the receiver treats zero as "engine side gone".
    senders: AtomicUsize,
    waker: Mutex<Option<Waker>>,
}

impl WakeState {
    fn notify(&self) {
        self.pending.store(true, Ordering::Release);
        if let Some(waker) = self.waker.lock().take() {
            waker.wake();
        }
    }
}

/// Future returned by [`UiEventReceiver::wait`]; resolves once a sender has signalled since the
/// previous wait completed. A signal that arrives before the future is polled is not lost.
pub struct UiEventWait<'a> {
    state: &'a WakeState,
}

impl Future for UiEventWait<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let state = self.state;
        if state.pending.swap(false, Ordering::AcqRel) {
            return Poll::Ready(());
        }
        *state.waker.lock() = Some(cx.waker().clone());
        // A sender may have signalled between the check above and storing the waker.
        if state.pending.swap(false, Ordering::AcqRel) {
            state.waker.lock().take();
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

/// Cloneable, thread-safe sending half handed to the engine.
#[derive(Debug)]
pub struct UiEventSink {
    tx: Sender<UiEvent>,
    wake: Arc<WakeState>,
}

impl Clone for UiEventSink {
    fn clone(&self) -> Self {
        self.wake.senders.fetch_add(1, Ordering::AcqRel);
        Self {
            tx: self.tx.clone(),
            wake: Arc::clone(&self.wake),
        }
    }
}

impl Drop for UiEventSink {
    fn drop(&mut self) {
        if self.wake.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Last sender: wake the pump so it can observe the disconnect and stop.
            self.wake.notify();
        }
    }
}

impl UiEventSink {
    /// Returns `false` once the UI side has gone away. Also wakes the foreground pump.
    #[must_use]
    pub fn send(&self, event: UiEvent) -> bool {
        let sent = self.tx.send(event).is_ok();
        if sent {
            self.wake.notify();
        }
        sent
    }
}

/// Receiving half owned by the GPUI foreground task.
#[derive(Debug)]
pub struct UiEventReceiver {
    rx: Receiver<UiEvent>,
    wake: Arc<WakeState>,
}

impl UiEventReceiver {
    /// Wait until the engine has pushed an event (or every sink has been dropped). Cheap to call
    /// in a loop: it costs nothing while idle. Call [`Self::try_drain`] after it resolves.
    pub fn wait(&self) -> UiEventWait<'_> {
        UiEventWait { state: &self.wake }
    }

    /// `true` once every [`UiEventSink`] has been dropped (buffered events may remain).
    #[must_use]
    pub fn senders_gone(&self) -> bool {
        self.wake.senders.load(Ordering::Acquire) == 0
    }

    /// Drain every queued event without blocking, coalescing snapshots and redundant
    /// per-record/status updates across the whole batch in linear time.
    ///
    /// Returns `None` once all senders have disconnected and no buffered events remain.
    #[must_use]
    pub fn try_drain(&self) -> Option<Vec<UiEvent>> {
        let mut raw = Vec::new();
        let mut disconnected = false;
        loop {
            match self.rx.try_recv() {
                Ok(event) => raw.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if raw.is_empty() {
            return if disconnected { None } else { Some(Vec::new()) };
        }

        let mut out = Vec::with_capacity(raw.len());
        let mut seen_state = false;
        let mut seen_pending = false;
        let mut seen_approvals = false;
        let mut seen_devices = false;
        let mut seen_mcp = false;
        let mut seen_update = false;
        let mut seen_records = HashSet::new();
        let mut seen_sse = HashSet::new();

        for event in raw.into_iter().rev() {
            let keep = match &event {
                UiEvent::StateUpdated(_) => {
                    let first = !seen_state;
                    seen_state = true;
                    first
                }
                UiEvent::RecordUpdated { record_id, .. } => seen_records.insert(record_id.clone()),
                UiEvent::SseEventsAppended { record_id, .. } => seen_sse.insert(record_id.clone()),
                UiEvent::PendingGatesChanged(_) => {
                    let first = !seen_pending;
                    seen_pending = true;
                    first
                }
                UiEvent::ApprovalRequested(_) => {
                    let first = !seen_approvals;
                    seen_approvals = true;
                    first
                }
                UiEvent::DeviceStatusChanged(_) => {
                    let first = !seen_devices;
                    seen_devices = true;
                    first
                }
                UiEvent::McpStatusChanged(_) => {
                    let first = !seen_mcp;
                    seen_mcp = true;
                    first
                }
                UiEvent::UpdateAvailable(_) => {
                    let first = !seen_update;
                    seen_update = true;
                    first
                }
                UiEvent::UtilityWindowRoute(_)
                | UiEvent::Toast(_)
                | UiEvent::ConnectionLost(_)
                | UiEvent::ConnectionRestored => true,
            };
            if keep {
                out.push(event);
            }
        }
        out.reverse();
        Some(out)
    }

    /// Drain every queued event without blocking, returning an empty vector if disconnected.
    #[must_use]
    pub fn drain(&self) -> Vec<UiEvent> {
        self.try_drain().unwrap_or_default()
    }

    /// Block up to `timeout` waiting for the next event.
    #[must_use]
    pub fn recv_timeout(&self, timeout: Duration) -> Option<UiEvent> {
        self.rx.recv_timeout(timeout).ok()
    }
}

/// Create a paired UI event sink and receiver.
#[must_use]
pub fn ui_event_channel() -> (UiEventSink, UiEventReceiver) {
    let (tx, rx) = mpsc::channel();
    let wake = Arc::new(WakeState {
        senders: AtomicUsize::new(1),
        ..WakeState::default()
    });
    (
        UiEventSink {
            tx,
            wake: Arc::clone(&wake),
        },
        UiEventReceiver { rx, wake },
    )
}

// ---------------------------------------------------------------------------
// The bridge trait
// ---------------------------------------------------------------------------

/// Every operation the desktop UI performs against the engine.
///
/// Grouped like the Electron preload bridge + `/api` client it replaces. Payloads that are
/// platform-specific and still evolving in `streamglass-platform` (device actions, replay jobs,
/// session files) travel as `serde_json::Value` with the same shape as today's IPC payloads.
pub trait UiBackendBridge: Send + Sync {
    // --- lifecycle -------------------------------------------------------
    /// Restore owned proxy settings before the desktop exits.
    fn prepare_quit(&self) -> BridgeResult<QuitPrepareResult> {
        Ok(QuitPrepareResult {
            remaining_proxy_targets: Vec::new(),
            errors: Vec::new(),
        })
    }
    /// Resume monitoring after the user cancels a quit attempt.
    fn resume_after_cancelled_quit(&self) -> BridgeResult<()> {
        Ok(())
    }
    /// `<userData>` directory (preferences, zoom, workspaces).
    fn data_dir(&self) -> PathBuf;
    /// Register the UI's event sink; the engine pushes [`UiEvent`]s to it.
    fn subscribe(&self, sink: UiEventSink);
    /// Full current state (`/api/state`).
    fn snapshot(&self) -> BridgeResult<EngineSnapshot>;
    fn about_info(&self) -> BridgeResult<AboutInfo>;
    fn update_status(&self, force: bool) -> BridgeResult<Option<UpdateInfo>>;

    // --- capture -----------------------------------------------------------
    /// Pause/resume (or start, when the proxy is stopped) capture and rules.
    fn toggle_capture(&self) -> BridgeResult<SettingsSnapshot>;
    fn toggle_proxy(&self) -> BridgeResult<SettingsSnapshot>;
    /// Delete unpinned captures, optionally only one device's. Returns the number removed.
    fn clear_captures(&self, device: Option<String>) -> BridgeResult<usize>;
    fn delete_records(&self, ids: Vec<String>) -> BridgeResult<usize>;
    fn pin_record(&self, id: String, pinned: bool) -> BridgeResult<()>;
    /// Add a capture to, or remove it from, the sidebar's Saved list.
    fn set_record_saved(&self, id: String, saved: bool) -> BridgeResult<()>;
    fn annotate_record(&self, id: String, annotation: CaptureAnnotation) -> BridgeResult<()>;
    /// Full record with bodies/events for the read-only inspector.
    fn get_record_detail(&self, id: String) -> BridgeResult<Option<CaptureRecord>>;
    /// Lazy-load the full decoded body text for a spilled (or in-memory) request/response body.
    fn load_full_body(&self, id: String, side: BodySide) -> BridgeResult<String>;
    /// Lazy-load the raw wire bytes for a spilled (or in-memory) request/response body.
    fn load_full_body_raw(&self, id: String, side: BodySide) -> BridgeResult<Vec<u8>>;
    /// Lazy-load all SSE events (in-memory plus any spilled NDJSON events) for a capture.
    fn load_all_events(&self, id: String) -> BridgeResult<Vec<SseEvent>>;
    fn get_record_analysis(&self, id: String) -> BridgeResult<Value>;
    fn search(&self, request: SearchRequest) -> BridgeResult<SearchResponse>;
    /// Reverse-DNS names for LAN client addresses.
    fn device_names(&self, addresses: Vec<String>) -> BridgeResult<BTreeMap<String, String>>;

    // --- settings & LAN ------------------------------------------------------
    fn settings_update(&self, update: SettingsUpdate) -> BridgeResult<SettingsSnapshot>;
    fn settings_resolve_lan_device(&self, address: String, allow: bool) -> BridgeResult<()>;
    fn settings_forget_lan_device(&self, address: String) -> BridgeResult<()>;

    // --- rules (breakpoints & scripts; validated by the engine) -------------
    fn save_rules(
        &self,
        kind: RuleKind,
        rules: Vec<Rule>,
        expected_revision: u64,
    ) -> BridgeResult<u64>;
    fn rules_import(&self, bundles: Vec<Value>) -> BridgeResult<RuleImportSummary>;
    fn rules_create_folder(&self, input: FolderMutation) -> BridgeResult<RuleFolder>;
    fn rules_update_folder(&self, id: String, input: FolderMutation) -> BridgeResult<RuleFolder>;
    fn rules_delete_folder(&self, id: String) -> BridgeResult<()>;

    // --- traffic tools, scenarios, codecs, productivity ----------------------
    fn get_traffic_tools(&self) -> BridgeResult<TrafficRulesConfig>;
    fn save_traffic_tools(
        &self,
        config: TrafficRulesConfig,
        expected_revision: u64,
    ) -> BridgeResult<u64>;
    fn save_scenarios(&self, scenarios: Vec<ScenarioConfig>) -> BridgeResult<()>;
    fn get_codecs(&self) -> BridgeResult<Vec<CodecProfile>>;
    fn save_codecs(&self, codecs: Vec<CodecProfile>) -> BridgeResult<()>;
    /// Session-only codec key; never persisted.
    fn set_codec_key(&self, codec_id: String, key: String) -> BridgeResult<()>;
    /// Decode a captured record's response body using the engine's codecs and session keys.
    ///
    /// Default fallback runs `streamglass_core::decode_message` with empty session keys so
    /// keyless codecs work on mocks and existing implementors stay compatible.
    fn decode_record(&self, id: &str, codec_id: Option<&str>) -> BridgeResult<Value> {
        let record = self
            .get_record_detail(id.to_string())?
            .ok_or_else(|| BridgeError::NotFound(format!("Record {id} not found")))?;
        let response = record.response.as_ref().ok_or_else(|| {
            BridgeError::Validation("Record has no response body to decode".into())
        })?;
        let codecs = self.get_codecs()?;
        let url = response.url.as_deref().unwrap_or(&record.url);
        let decoded = streamglass_core::decode_message(
            &codecs,
            &HashMap::new(),
            None,
            url,
            response,
            codec_id,
            record.request.as_ref(),
        )
        .map_err(|e| BridgeError::Validation(e.to_string()))?;
        serde_json::to_value(decoded).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    /// Decode a paused breakpoint gate's response body using the engine's codecs and session keys.
    ///
    /// Default fallback runs `streamglass_core::decode_message` with empty session keys so
    /// keyless codecs work on mocks and existing implementors stay compatible.
    fn decode_pending_gate(&self, token: &str, codec_id: Option<&str>) -> BridgeResult<Value> {
        let snapshot = self.snapshot()?;
        let gate = snapshot
            .pending
            .iter()
            .find(|g| g.token == token)
            .ok_or_else(|| BridgeError::NotFound(format!("Pending gate {token} not found")))?;
        let response: HttpMessage = serde_json::from_value(gate.value.clone()).map_err(|e| {
            BridgeError::Validation(format!("Paused gate is not an HTTP message: {e}"))
        })?;
        let codecs = self.get_codecs()?;
        let record = self
            .get_record_detail(gate.record_id.clone())
            .ok()
            .flatten();
        let url = response
            .url
            .as_deref()
            .or(gate.url.as_deref())
            .or_else(|| record.as_ref().map(|r| r.url.as_str()))
            .unwrap_or_default();
        let decoded = streamglass_core::decode_message(
            &codecs,
            &HashMap::new(),
            None,
            url,
            &response,
            codec_id,
            record.as_ref().and_then(|r| r.request.as_ref()),
        )
        .map_err(|e| BridgeError::Validation(e.to_string()))?;
        serde_json::to_value(decoded).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn get_productivity(&self) -> BridgeResult<ProductivityConfig>;
    fn save_productivity(
        &self,
        config: ProductivityConfig,
        expected_revision: u64,
    ) -> BridgeResult<u64>;

    // --- breakpoint gates & approvals ---------------------------------------
    fn resolve_gate(&self, token: String, resolution: GateResolution) -> BridgeResult<()>;
    fn approvals(&self) -> BridgeResult<Vec<ApprovalRequest>>;
    /// Resolve an MCP approval (`AiApprovalPrompt`).
    fn approve_mcp(&self, id: String, decision: ApprovalDecision) -> BridgeResult<()>;
    /// Resolve a LAN device prompt (`LanDevicePrompt`).
    fn approve_lan(&self, address: String, decision: ApprovalDecision) -> BridgeResult<()>;

    // --- replay / repeat ------------------------------------------------------
    /// Edit-and-resend (Tools > Replay). Returns the new record id.
    fn replay(&self, request: Value) -> BridgeResult<String>;
    /// Start a repeated replay job (Tools > Repeat). Returns the job id.
    fn repeat_start(&self, config: Value) -> BridgeResult<String>;
    fn repeat_cancel(&self, job_id: String) -> BridgeResult<()>;
    fn repeat_jobs(&self) -> BridgeResult<Value>;

    // --- capture sessions -----------------------------------------------------
    fn sessions_list(&self) -> BridgeResult<Vec<CaptureSessionMeta>>;
    fn sessions_save(&self, name: String) -> BridgeResult<CaptureSessionMeta>;
    fn sessions_get(&self, id: String) -> BridgeResult<Value>;
    fn sessions_delete(&self, id: String) -> BridgeResult<()>;
    fn sessions_import(&self, bytes: Vec<u8>) -> BridgeResult<CaptureSessionMeta>;
    fn sessions_export(&self, id: String) -> BridgeResult<ExportPayload>;

    // --- configuration workspaces ---------------------------------------------
    fn workspaces_list(&self) -> BridgeResult<WorkspaceList>;
    fn workspaces_save(&self, id: Option<String>, name: String) -> BridgeResult<WorkspaceList>;
    fn workspaces_load(&self, id: String) -> BridgeResult<WorkspaceList>;
    fn workspaces_rename(&self, id: String, name: String) -> BridgeResult<WorkspaceList>;
    fn workspaces_delete(&self, id: String) -> BridgeResult<WorkspaceList>;

    // --- devices & setup ---------------------------------------------------------
    fn devices_inventory(&self) -> BridgeResult<DeviceInventory>;
    /// Watch inventory only while the Connect a Device window is open.
    fn devices_watch(&self, enabled: bool) -> BridgeResult<()>;
    fn devices_list(&self, options: Value) -> BridgeResult<Value>;
    fn devices_connect(&self, input: Value) -> BridgeResult<Value>;
    fn devices_disconnect(&self, input: Value) -> BridgeResult<Value>;
    fn devices_revert_all(&self, input: Value) -> BridgeResult<Value>;
    fn devices_set_options(&self, patch: Value) -> BridgeResult<Value>;
    fn devices_action(&self, action: Value) -> BridgeResult<Value>;
    fn devices_confirm_user_cert(&self, input: Value) -> BridgeResult<Value>;
    fn devices_reopen_cert_installer(&self, input: Value) -> BridgeResult<Value>;
    fn devices_start_adb_pairing(&self, input: Value) -> BridgeResult<Value>;
    fn devices_cancel_adb_pairing(&self, input: Value) -> BridgeResult<Value>;
    fn devices_setup_site(&self, input: Value) -> BridgeResult<Value>;
    fn devices_reboot_simulator(&self, input: Value) -> BridgeResult<Value>;
    /// Simulators and devices from every device driver, with what each supports.
    fn device_catalog(&self) -> BridgeResult<DeviceCatalog>;
    fn device_apps(&self, device_id: String) -> BridgeResult<Vec<DeviceApp>>;
    /// Typed device action; the engine validates it against the device before running it.
    fn device_perform(
        &self,
        device_id: String,
        action: DeviceAction,
    ) -> BridgeResult<ActionOutcome>;
    /// Saved screenshots and recordings, newest first; `None` lists every device's.
    fn device_media(
        &self,
        device_id: Option<String>,
        limit: usize,
    ) -> BridgeResult<Vec<DeviceMedia>>;
    /// Device actions taken in Streamglass, newest first; `None` lists every device's.
    fn device_activity(
        &self,
        device_id: Option<String>,
        limit: usize,
    ) -> BridgeResult<Vec<ActivityEntry>>;
    /// Device log lines matching `query`; pass the returned cursor as `after` to follow.
    fn device_logs(&self, device_id: String, query: LogQuery) -> BridgeResult<LogBatch>;
    /// One folder of an app's data.
    fn device_files(
        &self,
        device_id: String,
        bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<Vec<FileEntry>>;
    /// A typed preview of one file in an app's data.
    fn device_read_file(
        &self,
        device_id: String,
        bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<FileContents>;
    /// The views on screen with an accessibility audit.
    fn device_view_tree(&self, device_id: String) -> BridgeResult<ViewTree>;
    /// Capture the screen now; returns a PNG path that the next frames replace.
    fn device_frame(&self, device_id: String) -> BridgeResult<PathBuf>;
    /// Whether the screen can be touched, or only watched.
    fn device_input_support(&self, device_id: String) -> BridgeResult<InputSupport>;
    /// Touch, drag, type or press a key on the device screen.
    fn device_input(&self, device_id: String, command: InputCommand) -> BridgeResult<()>;
    /// One reading of how hard an app is working on a device.
    fn device_profile(&self, device_id: String, app_id: String) -> BridgeResult<ProfileSample>;
    /// Which helper programs are installed and what installing each missing one would do.
    fn tool_reports(&self) -> BridgeResult<Vec<ToolReport>>;
    /// Install one helper program. Only called after the person presses its button.
    fn install_tool(&self, tool: Tool) -> BridgeResult<InstallOutcome>;

    // --- agent (MCP) -------------------------------------------------------------
    fn mcp_status(&self) -> BridgeResult<McpStatus>;
    fn mcp_set_enabled(&self, enabled: bool) -> BridgeResult<McpStatus>;
    fn mcp_rotate_token(&self) -> BridgeResult<McpStatus>;
    fn mcp_forget_redirect(&self, target: String) -> BridgeResult<McpStatus>;
    /// Client config text for "Copy config" (contains the bearer token).
    fn mcp_copy_config(&self) -> BridgeResult<String>;

    // --- export --------------------------------------------------------------------
    fn export_record(&self, id: String, kind: ExportKind) -> BridgeResult<ExportPayload>;
    fn export_all(&self) -> BridgeResult<ExportPayload>;
    /// One ZIP for the given captures. With `kind` `None` it holds their cURL, request, response
    /// and (when present) SSE event exports ("Export all"); with a kind, only that format.
    fn export_bundle(
        &self,
        ids: Vec<String>,
        kind: Option<ExportKind>,
    ) -> BridgeResult<ExportPayload>;
    /// cURL command text for Cmd+C / "Export cURL".
    fn curl_command(&self, id: String) -> BridgeResult<String>;
}

/// Names of every [`UiBackendBridge`] operation, in trait order (documentation and coverage
/// tests).
pub const BRIDGE_OPERATIONS: &[&str] = &[
    "data_dir",
    "subscribe",
    "snapshot",
    "about_info",
    "update_status",
    "toggle_capture",
    "toggle_proxy",
    "clear_captures",
    "delete_records",
    "pin_record",
    "set_record_saved",
    "annotate_record",
    "get_record_detail",
    "get_record_analysis",
    "search",
    "device_names",
    "settings_update",
    "settings_resolve_lan_device",
    "settings_forget_lan_device",
    "save_rules",
    "rules_import",
    "rules_create_folder",
    "rules_update_folder",
    "rules_delete_folder",
    "get_traffic_tools",
    "save_traffic_tools",
    "save_scenarios",
    "get_codecs",
    "save_codecs",
    "set_codec_key",
    "decode_record",
    "decode_pending_gate",
    "get_productivity",
    "save_productivity",
    "resolve_gate",
    "approvals",
    "approve_mcp",
    "approve_lan",
    "replay",
    "repeat_start",
    "repeat_cancel",
    "repeat_jobs",
    "sessions_list",
    "sessions_save",
    "sessions_get",
    "sessions_delete",
    "sessions_import",
    "sessions_export",
    "workspaces_list",
    "workspaces_save",
    "workspaces_load",
    "workspaces_rename",
    "workspaces_delete",
    "devices_inventory",
    "devices_watch",
    "devices_list",
    "devices_connect",
    "devices_disconnect",
    "devices_revert_all",
    "devices_set_options",
    "devices_action",
    "devices_confirm_user_cert",
    "devices_reopen_cert_installer",
    "devices_start_adb_pairing",
    "devices_cancel_adb_pairing",
    "devices_setup_site",
    "devices_reboot_simulator",
    "device_catalog",
    "device_apps",
    "device_perform",
    "device_media",
    "device_activity",
    "device_logs",
    "device_files",
    "device_read_file",
    "device_view_tree",
    "device_frame",
    "device_input_support",
    "device_profile",
    "tool_reports",
    "install_tool",
    "device_input",
    "mcp_status",
    "mcp_set_enabled",
    "mcp_rotate_token",
    "mcp_forget_redirect",
    "mcp_copy_config",
    "export_record",
    "export_all",
    "export_bundle",
    "curl_command",
];

/// Thread-safe handle to a [`UiBackendBridge`] implementation.
pub type SharedBridge = Arc<dyn UiBackendBridge>;

/// Parse the JSON payload returned by [`UiBackendBridge::decode_record`] and
/// [`UiBackendBridge::decode_pending_gate`].
pub fn parse_codec_decode(value: Value) -> Result<CodecDecodeResult, String> {
    if let Ok(decoded) = serde_json::from_value::<CodecDecodeResult>(value.clone()) {
        return Ok(decoded);
    }
    let body = value
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| "Decoded response payload is missing 'body'".to_string())?
        .to_string();
    let codec_id = value
        .get("codecId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let warning = value
        .get("warning")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let editable = value
        .get("editable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(CodecDecodeResult {
        codec_id,
        body,
        editable,
        warning,
    })
}

// ---------------------------------------------------------------------------
// In-memory mock
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MockInner {
    snapshot: EngineSnapshot,
    details: HashMap<String, CaptureRecord>,
    full_bodies: HashMap<(String, BodySide), Vec<u8>>,
    spilled_events: HashMap<String, Vec<SseEvent>>,
    calls: Vec<String>,
    sinks: Vec<UiEventSink>,
    mcp: McpStatus,
    approvals: Vec<ApprovalRequest>,
    import_seq: u64,
    fail_next: Option<BridgeError>,
    device_catalog: DeviceCatalog,
    device_apps: HashMap<String, Vec<DeviceApp>>,
    device_actions: Vec<(String, DeviceAction)>,
    device_features: MockDeviceFeatures,
    device_inputs: Vec<(String, InputCommand)>,
    installed_tools: Vec<Tool>,
    profile_reads: usize,
}

/// Seeded results for the mock's device feature calls; a missing seed answers like a
/// device without that feature.
#[derive(Clone, Default)]
pub struct MockDeviceFeatures {
    pub activity: Vec<ActivityEntry>,
    pub logs: Option<Vec<LogLine>>,
    /// Folder listings keyed by path, `""` for the top.
    pub files: HashMap<String, Vec<FileEntry>>,
    pub previews: HashMap<String, FileContents>,
    pub view_tree: Option<ViewTree>,
    pub frame: Option<PathBuf>,
    /// What the screen allows; `None` answers like a device with no input tools.
    pub input: Option<InputSupport>,
    /// Per-device answers that win over `input`.
    pub input_by_device: HashMap<String, InputSupport>,
    /// Readings `device_profile` hands out in turn, starting over at the end.
    pub profile: Vec<ProfileSample>,
    /// What `tool_reports` answers; installing a tool flips it to ready.
    pub tools: Vec<ToolReport>,
    /// Set to make `install_tool` fail with this text.
    pub install_error: Option<String>,
}

fn not_supported(what: &str) -> BridgeError {
    BridgeError::Conflict(format!("This device doesn't support {what}"))
}

/// In-memory bridge for headless UI tests and previews. Mutating calls update the snapshot
/// like the engine would and broadcast `StateUpdated`; every call is recorded in
/// [`MockBridge::calls`].
#[derive(Clone, Default)]
pub struct MockBridge {
    inner: Arc<Mutex<MockInner>>,
    data_dir: PathBuf,
}

impl MockBridge {
    /// Create a mock bridge rooted at `data_dir`.
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MockInner::default())),
            data_dir: data_dir.into(),
        }
    }

    /// Seed the initial snapshot before subscribing views.
    #[must_use]
    pub fn with_snapshot(self, snapshot: EngineSnapshot) -> Self {
        self.inner.lock().snapshot = snapshot;
        self
    }

    /// Seed the catalog returned by [`UiBackendBridge::device_catalog`].
    #[must_use]
    pub fn with_device_catalog(self, catalog: DeviceCatalog) -> Self {
        self.inner.lock().device_catalog = catalog;
        self
    }

    /// Seed the installed apps returned by [`UiBackendBridge::device_apps`].
    pub fn insert_device_apps(&self, device_id: impl Into<String>, apps: Vec<DeviceApp>) {
        self.inner.lock().device_apps.insert(device_id.into(), apps);
    }

    /// Seed what device logs, storage, inspection and activity calls return.
    #[must_use]
    pub fn with_device_features(self, features: MockDeviceFeatures) -> Self {
        self.inner.lock().device_features = features;
        self
    }

    /// Device actions performed so far, in order.
    #[must_use]
    pub fn device_actions(&self) -> Vec<(String, DeviceAction)> {
        self.inner.lock().device_actions.clone()
    }

    /// Tools whose install button was pressed, in order.
    #[must_use]
    pub fn installed_tools(&self) -> Vec<Tool> {
        self.inner.lock().installed_tools.clone()
    }

    /// Touches, drags, typing and keys sent to devices, oldest first.
    #[must_use]
    pub fn device_inputs(&self) -> Vec<(String, InputCommand)> {
        self.inner.lock().device_inputs.clone()
    }

    /// Insert a full [`CaptureRecord`] detail returned by `get_record_detail` and `export_record`.
    pub fn insert_detail(&self, record: CaptureRecord) {
        self.inner.lock().details.insert(record.id.clone(), record);
    }

    /// Seed a disk-spilled full body returned by [`UiBackendBridge::load_full_body`] and
    /// [`UiBackendBridge::load_full_body_raw`] in tests.
    pub fn insert_full_body(&self, id: impl Into<String>, side: BodySide, body: Vec<u8>) {
        self.inner
            .lock()
            .full_bodies
            .insert((id.into(), side), body);
    }

    /// Seed spilled SSE events appended by [`UiBackendBridge::load_all_events`] in tests.
    pub fn insert_spilled_events(&self, id: impl Into<String>, events: Vec<SseEvent>) {
        self.inner.lock().spilled_events.insert(id.into(), events);
    }

    /// Replace the snapshot and broadcast [`UiEvent::StateUpdated`] to subscribers.
    pub fn set_snapshot(&self, snapshot: EngineSnapshot) {
        self.inner.lock().snapshot = snapshot;
        self.broadcast_state();
    }

    /// Make the next fallible call return `error`.
    pub fn fail_next(&self, error: BridgeError) {
        self.inner.lock().fail_next = Some(error);
    }

    /// Return the sequence of bridge operation names invoked so far.
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.inner.lock().calls.clone()
    }

    /// Push an arbitrary event to every subscriber.
    pub fn emit(&self, event: UiEvent) {
        let sinks = self.inner.lock().sinks.clone();
        for sink in sinks {
            let _ = sink.send(event.clone());
        }
    }

    fn broadcast_state(&self) {
        let snapshot = self.inner.lock().snapshot.clone();
        self.emit(UiEvent::StateUpdated(Box::new(snapshot)));
    }

    fn call(&self, name: &str) -> BridgeResult<()> {
        let mut inner = self.inner.lock();
        inner.calls.push(name.to_string());
        match inner.fail_next.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn mutate<R>(
        &self,
        name: &str,
        edit: impl FnOnce(&mut EngineSnapshot) -> R,
    ) -> BridgeResult<R> {
        self.try_mutate(name, |s| Ok(edit(s)))
    }

    fn try_mutate<R>(
        &self,
        name: &str,
        edit: impl FnOnce(&mut EngineSnapshot) -> BridgeResult<R>,
    ) -> BridgeResult<R> {
        self.call(name)?;
        let result = {
            let mut inner = self.inner.lock();
            let value = edit(&mut inner.snapshot)?;
            inner.snapshot.revision += 1;
            value
        };
        self.broadcast_state();
        Ok(result)
    }
}

fn not_found(what: &str) -> BridgeError {
    BridgeError::NotFound(format!("{what} not found"))
}

impl UiBackendBridge for MockBridge {
    fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }
    fn subscribe(&self, sink: UiEventSink) {
        let mut inner = self.inner.lock();
        inner.calls.push("subscribe".into());
        inner.sinks.push(sink);
    }
    fn snapshot(&self) -> BridgeResult<EngineSnapshot> {
        self.call("snapshot")?;
        Ok(self.inner.lock().snapshot.clone())
    }
    fn about_info(&self) -> BridgeResult<AboutInfo> {
        self.call("about_info")?;
        Ok(AboutInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
        })
    }
    fn update_status(&self, _force: bool) -> BridgeResult<Option<UpdateInfo>> {
        self.call("update_status")?;
        Ok(None)
    }
    fn toggle_capture(&self) -> BridgeResult<SettingsSnapshot> {
        self.mutate("toggle_capture", |s| {
            let settings = Arc::make_mut(&mut s.settings);
            if !settings.proxy_running {
                settings.proxy_running = true;
                settings.settings.proxy_enabled = true;
                settings.settings.capture_paused = false;
            } else {
                settings.settings.capture_paused = !settings.settings.capture_paused;
            }
            settings.clone()
        })
    }
    fn toggle_proxy(&self) -> BridgeResult<SettingsSnapshot> {
        self.mutate("toggle_proxy", |s| {
            let settings = Arc::make_mut(&mut s.settings);
            settings.proxy_running = !settings.proxy_running;
            settings.settings.proxy_enabled = settings.proxy_running;
            settings.clone()
        })
    }
    fn clear_captures(&self, device: Option<String>) -> BridgeResult<usize> {
        self.mutate("clear_captures", |s| {
            let records = Arc::make_mut(&mut s.records);
            let before = records.len();
            records.retain(|r| {
                r.pinned
                    || device.as_deref().is_some_and(|d| {
                        r.device_id
                            .as_deref()
                            .filter(|id| !id.is_empty())
                            .unwrap_or(&r.device)
                            != d
                    })
            });
            before - records.len()
        })
    }
    fn delete_records(&self, ids: Vec<String>) -> BridgeResult<usize> {
        self.mutate("delete_records", |s| {
            let records = Arc::make_mut(&mut s.records);
            let before = records.len();
            records.retain(|r| !ids.contains(&r.id));
            before - records.len()
        })
    }
    fn pin_record(&self, id: String, pinned: bool) -> BridgeResult<()> {
        self.try_mutate("pin_record", |s| {
            let records = Arc::make_mut(&mut s.records);
            let row = records
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| not_found("Record"))?;
            Arc::make_mut(row).pinned = pinned;
            Ok(())
        })
    }
    fn set_record_saved(&self, id: String, saved: bool) -> BridgeResult<()> {
        self.try_mutate("set_record_saved", |s| {
            let records = Arc::make_mut(&mut s.records);
            let row = records
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| not_found("Record"))?;
            Arc::make_mut(row).saved = saved;
            Ok(())
        })
    }
    fn annotate_record(&self, id: String, annotation: CaptureAnnotation) -> BridgeResult<()> {
        self.try_mutate("annotate_record", |s| {
            let records = Arc::make_mut(&mut s.records);
            let row = records
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| not_found("Record"))?;
            Arc::make_mut(row).annotation = Some(annotation);
            Ok(())
        })
    }
    fn get_record_detail(&self, id: String) -> BridgeResult<Option<CaptureRecord>> {
        self.call("get_record_detail")?;
        Ok(self.inner.lock().details.get(&id).cloned())
    }
    fn load_full_body(&self, id: String, side: BodySide) -> BridgeResult<String> {
        self.call("load_full_body")?;
        let inner = self.inner.lock();
        if let Some(raw) = inner.full_bodies.get(&(id.clone(), side)) {
            return Ok(streamglass_core::bytes_to_utf8_lossy(raw));
        }
        let rec = inner.details.get(&id).ok_or_else(|| not_found("Record"))?;
        let msg = match side {
            BodySide::Request => rec.request.as_ref(),
            BodySide::Response => rec.response.as_ref(),
        }
        .ok_or_else(|| not_found("Body"))?;
        let bytes = streamglass_core::load_message_full_body(
            Some(&self.data_dir.join(streamglass_core::BODIES_SUBDIR)),
            msg,
        )
        .map_err(|e| BridgeError::Validation(e.to_string()))?;
        Ok(streamglass_core::bytes_to_utf8_lossy(&bytes))
    }
    fn load_full_body_raw(&self, id: String, side: BodySide) -> BridgeResult<Vec<u8>> {
        self.call("load_full_body_raw")?;
        let inner = self.inner.lock();
        if let Some(raw) = inner.full_bodies.get(&(id.clone(), side)) {
            return Ok(raw.clone());
        }
        let rec = inner.details.get(&id).ok_or_else(|| not_found("Record"))?;
        let msg = match side {
            BodySide::Request => rec.request.as_ref(),
            BodySide::Response => rec.response.as_ref(),
        }
        .ok_or_else(|| not_found("Body"))?;
        let bytes = streamglass_core::load_message_raw_body(
            Some(&self.data_dir.join(streamglass_core::BODIES_SUBDIR)),
            msg,
        )
        .map_err(|e| BridgeError::Validation(e.to_string()))?;
        Ok(bytes.to_vec())
    }
    fn load_all_events(&self, id: String) -> BridgeResult<Vec<SseEvent>> {
        self.call("load_all_events")?;
        let inner = self.inner.lock();
        let rec = inner.details.get(&id).ok_or_else(|| not_found("Record"))?;
        let mut events = rec.events.clone();
        if let Some(extra) = inner.spilled_events.get(&id) {
            events.extend(extra.iter().cloned());
        } else if let Some(rel) = rec.events_file.as_deref().filter(|s| !s.is_empty())
            && let Ok(extra) = streamglass_core::load_spilled_events(
                &self.data_dir.join(streamglass_core::BODIES_SUBDIR),
                rel,
            )
        {
            events.extend(extra);
        }
        Ok(events)
    }
    fn get_record_analysis(&self, _id: String) -> BridgeResult<Value> {
        self.call("get_record_analysis")?;
        Ok(Value::Null)
    }
    fn search(&self, request: SearchRequest) -> BridgeResult<SearchResponse> {
        self.call("search")?;
        let needle = request.query.to_lowercase();
        let ids = self
            .inner
            .lock()
            .snapshot
            .records
            .iter()
            .filter(|r| r.url.to_lowercase().contains(&needle))
            .map(|r| r.id.clone())
            .collect();
        Ok(SearchResponse { ids, warning: None })
    }
    fn device_names(&self, _addresses: Vec<String>) -> BridgeResult<BTreeMap<String, String>> {
        self.call("device_names")?;
        Ok(BTreeMap::new())
    }
    fn settings_update(&self, update: SettingsUpdate) -> BridgeResult<SettingsSnapshot> {
        self.mutate("settings_update", |s| {
            let settings = Arc::make_mut(&mut s.settings);
            let target = &mut settings.settings;
            if let Some(v) = update.capture_paused {
                target.capture_paused = v;
            }
            if let Some(v) = update.proxy_port {
                target.proxy_port = v;
            }
            if let Some(v) = update.listen_host {
                target.listen_host = v;
            }
            if let Some(v) = update.tls_domains {
                target.tls_domains = v;
            }
            if let Some(v) = update.lan_allowed_destinations {
                target.lan_allowed_destinations = v;
            }
            if let Some(v) = update.lan_device_expiry {
                target.lan_device_expiry = v;
            }
            if let Some(v) = update.inspected_storage_mib {
                target.inspected_storage_mib = v;
            }
            if let Some(v) = update.export_include_metadata {
                target.export_include_metadata = v;
            }
            settings.clone()
        })
    }
    fn settings_resolve_lan_device(&self, address: String, _allow: bool) -> BridgeResult<()> {
        self.mutate("settings_resolve_lan_device", |s| {
            s.lan_requests.retain(|r| r.address != address)
        })
    }
    fn settings_forget_lan_device(&self, address: String) -> BridgeResult<()> {
        self.mutate("settings_forget_lan_device", |s| {
            Arc::make_mut(&mut s.settings)
                .settings
                .lan_devices
                .retain(|d| *d != address)
        })
    }
    fn save_rules(
        &self,
        kind: RuleKind,
        rules: Vec<Rule>,
        expected_revision: u64,
    ) -> BridgeResult<u64> {
        self.try_mutate("save_rules", |s| {
            if expected_revision != s.rules_revision {
                return Err(BridgeError::Conflict(
                    "Rules changed elsewhere. Reload and try again.".into(),
                ));
            }
            let other = |r: &Rule| r.kind() != kind_name(kind);
            let target = Arc::make_mut(&mut s.rules);
            target.retain(other);
            target.extend(rules);
            s.rules_revision += 1;
            Ok(s.rules_revision)
        })
    }
    fn rules_import(&self, bundles: Vec<Value>) -> BridgeResult<RuleImportSummary> {
        self.call("rules_import")?;
        if bundles.is_empty() || bundles.len() > MAX_RULE_BUNDLE_FILES {
            return Err(BridgeError::Validation(
                "Choose one or more Streamglass rule files".into(),
            ));
        }
        const PORTABLE_KEYS: &[&str] = &[
            "name",
            "pattern",
            "method",
            "stages",
            "breakpoint",
            "script",
        ];
        let summary = {
            let mut inner = self.inner.lock();
            let mut order = (inner.snapshot.rules.len() + 1) as f64;
            for folder in inner.snapshot.folders.iter() {
                if folder.parent_id.is_none()
                    && let Some(o) = folder.order
                    && o.is_finite()
                {
                    order = order.max(o);
                }
            }
            for rule in inner.snapshot.rules.iter() {
                if rule.folder_id.is_none()
                    && let Some(o) = rule.order
                    && o.is_finite()
                {
                    order = order.max(o);
                }
            }
            let mut seq = inner.import_seq;
            let mut imported = Vec::new();
            for bundle in &bundles {
                let Some(obj) = bundle.as_object() else {
                    return Err(BridgeError::Validation(
                        "Expected a Streamglass rule file (version 1)".into(),
                    ));
                };
                let valid_envelope = obj.len() == 3
                    && obj.get("format").and_then(Value::as_str) == Some(RULE_BUNDLE_FORMAT)
                    && obj.get("version").and_then(Value::as_i64) == Some(RULE_BUNDLE_VERSION);
                let Some(rules_arr) = obj.get("rules").and_then(Value::as_array) else {
                    return Err(BridgeError::Validation(
                        "Expected a Streamglass rule file (version 1)".into(),
                    ));
                };
                if !valid_envelope || rules_arr.is_empty() {
                    return Err(BridgeError::Validation(
                        "Expected a Streamglass rule file (version 1)".into(),
                    ));
                }
                if inner.snapshot.rules.len() + imported.len() + rules_arr.len() > MAX_RULES {
                    return Err(BridgeError::Validation(
                        "Import would exceed the profile limit of 500 rules".into(),
                    ));
                }
                for entry in rules_arr {
                    let rule_obj = entry
                        .as_object()
                        .ok_or_else(|| BridgeError::Validation("Invalid shared rule".into()))?;
                    if rule_obj
                        .keys()
                        .any(|key| !PORTABLE_KEYS.contains(&key.as_str()))
                    {
                        return Err(BridgeError::Validation("Invalid shared rule".into()));
                    }
                    let mut extra = Map::new();
                    if let Some(name_val) = rule_obj.get("name") {
                        let name_str = name_val
                            .as_str()
                            .ok_or_else(|| BridgeError::Validation("Invalid shared rule".into()))?;
                        extra.insert("name".into(), Value::String(name_str.to_string()));
                    }
                    let pattern = match rule_obj.get("pattern") {
                        None => String::new(),
                        Some(v) => v
                            .as_str()
                            .ok_or_else(|| BridgeError::Validation("Invalid shared rule".into()))?
                            .to_string(),
                    };
                    let method = match rule_obj.get("method") {
                        None => "*".into(),
                        Some(v) => v
                            .as_str()
                            .ok_or_else(|| BridgeError::Validation("Invalid shared rule".into()))?
                            .to_string(),
                    };
                    let stages = match rule_obj.get("stages") {
                        None => Vec::new(),
                        Some(v) => {
                            let arr = v.as_array().ok_or_else(|| {
                                BridgeError::Validation("Invalid shared rule".into())
                            })?;
                            let mut parsed = Vec::with_capacity(arr.len());
                            for item in arr {
                                let stage = item.as_str().ok_or_else(|| {
                                    BridgeError::Validation("Invalid shared rule".into())
                                })?;
                                parsed.push(stage.to_string());
                            }
                            parsed
                        }
                    };
                    let breakpoint = match rule_obj.get("breakpoint") {
                        None => true,
                        Some(v) => v
                            .as_bool()
                            .ok_or_else(|| BridgeError::Validation("Invalid shared rule".into()))?,
                    };
                    let script = match rule_obj.get("script") {
                        None => None,
                        Some(v) => Some(
                            v.as_str()
                                .ok_or_else(|| {
                                    BridgeError::Validation("Invalid shared rule".into())
                                })?
                                .to_string(),
                        ),
                    };
                    order += 1.0;
                    seq += 1;
                    imported.push(Rule {
                        id: format!("mock-imported-{seq}"),
                        pattern,
                        method,
                        stages,
                        script,
                        breakpoint: Some(breakpoint),
                        enabled: Some(false),
                        order: Some(order),
                        folder_id: None,
                        extra,
                    });
                }
            }
            let mut combined = (*inner.snapshot.rules).clone();
            combined.extend(imported.iter().cloned());
            streamglass_core::validate_rules(&combined, &inner.snapshot.folders)
                .map_err(|e| BridgeError::Validation(e.to_string()))?;
            let ordered = streamglass_core::ordered_rules(&combined, &inner.snapshot.folders);
            inner.import_seq = seq;
            inner.snapshot.rules = Arc::new(ordered);
            inner.snapshot.rules_revision += 1;
            inner.snapshot.revision += 1;
            let scripts = imported
                .iter()
                .filter(|r| r.breakpoint == Some(false))
                .count();
            RuleImportSummary {
                breakpoints: imported.len() - scripts,
                scripts,
            }
        };
        self.broadcast_state();
        Ok(summary)
    }
    fn rules_create_folder(&self, input: FolderMutation) -> BridgeResult<RuleFolder> {
        self.mutate("rules_create_folder", |s| {
            let folder = RuleFolder {
                id: format!("folder-{}", s.folders.len() + 1),
                name: input.name.unwrap_or_default(),
                kind: input.kind.unwrap_or_else(|| "breakpoints".into()),
                parent_id: input.parent_id.flatten(),
                enabled: input.enabled,
                expanded: input.expanded,
                order: input.order,
            };
            Arc::make_mut(&mut s.folders).push(folder.clone());
            folder
        })
    }
    fn rules_update_folder(&self, id: String, input: FolderMutation) -> BridgeResult<RuleFolder> {
        self.try_mutate("rules_update_folder", |s| {
            let folder = Arc::make_mut(&mut s.folders)
                .iter_mut()
                .find(|f| f.id == id)
                .ok_or_else(|| not_found("Folder"))?;
            if let Some(name) = input.name {
                folder.name = name;
            }
            if let Some(parent) = input.parent_id {
                folder.parent_id = parent;
            }
            if input.enabled.is_some() {
                folder.enabled = input.enabled;
            }
            if input.expanded.is_some() {
                folder.expanded = input.expanded;
            }
            Ok(folder.clone())
        })
    }
    fn rules_delete_folder(&self, id: String) -> BridgeResult<()> {
        self.mutate("rules_delete_folder", |s| {
            Arc::make_mut(&mut s.folders).retain(|f| f.id != id)
        })
    }
    fn get_traffic_tools(&self) -> BridgeResult<TrafficRulesConfig> {
        self.call("get_traffic_tools")?;
        Ok(TrafficRulesConfig::default())
    }
    fn save_traffic_tools(
        &self,
        config: TrafficRulesConfig,
        _expected_revision: u64,
    ) -> BridgeResult<u64> {
        self.mutate("save_traffic_tools", |s| {
            s.traffic_tools = Arc::new(config.summary());
            s.traffic_tools_revision += 1;
            s.traffic_tools_revision
        })
    }
    fn save_scenarios(&self, scenarios: Vec<ScenarioConfig>) -> BridgeResult<()> {
        self.mutate("save_scenarios", |s| s.scenarios = Arc::new(scenarios))
    }
    fn get_codecs(&self) -> BridgeResult<Vec<CodecProfile>> {
        self.call("get_codecs")?;
        Ok(Vec::new())
    }
    fn save_codecs(&self, _codecs: Vec<CodecProfile>) -> BridgeResult<()> {
        self.call("save_codecs")
    }
    fn set_codec_key(&self, _codec_id: String, _key: String) -> BridgeResult<()> {
        self.call("set_codec_key")
    }
    fn get_productivity(&self) -> BridgeResult<ProductivityConfig> {
        self.call("get_productivity")?;
        Ok(ProductivityConfig::default())
    }
    fn save_productivity(
        &self,
        config: ProductivityConfig,
        _expected_revision: u64,
    ) -> BridgeResult<u64> {
        self.mutate("save_productivity", |s| {
            s.productivity.fields = config.fields.len();
            s.productivity.assertions = config.assertions.len();
            s.saved_filters = Arc::new(config.views);
            s.productivity.revision += 1;
            s.productivity.revision
        })
    }
    fn resolve_gate(&self, token: String, _resolution: GateResolution) -> BridgeResult<()> {
        self.mutate("resolve_gate", |s| s.pending.retain(|g| g.token != token))?;
        let pending = self.inner.lock().snapshot.pending.clone();
        self.emit(UiEvent::PendingGatesChanged(pending));
        Ok(())
    }
    fn approvals(&self) -> BridgeResult<Vec<ApprovalRequest>> {
        self.call("approvals")?;
        Ok(self.inner.lock().approvals.clone())
    }
    fn approve_mcp(&self, id: String, _decision: ApprovalDecision) -> BridgeResult<()> {
        self.call("approve_mcp")?;
        let remaining = {
            let mut inner = self.inner.lock();
            inner.approvals.retain(|a| a.id != id);
            inner.approvals.clone()
        };
        self.emit(UiEvent::ApprovalRequested(remaining));
        Ok(())
    }
    fn approve_lan(&self, address: String, _decision: ApprovalDecision) -> BridgeResult<()> {
        self.mutate("approve_lan", |s| {
            s.lan_requests.retain(|r| r.address != address)
        })
    }
    fn replay(&self, _request: Value) -> BridgeResult<String> {
        self.call("replay")?;
        Ok("replay-1".into())
    }
    fn repeat_start(&self, _config: Value) -> BridgeResult<String> {
        self.call("repeat_start")?;
        Ok("job-1".into())
    }
    fn repeat_cancel(&self, _job_id: String) -> BridgeResult<()> {
        self.call("repeat_cancel")
    }
    fn repeat_jobs(&self) -> BridgeResult<Value> {
        self.call("repeat_jobs")?;
        Ok(Value::Array(Vec::new()))
    }
    fn sessions_list(&self) -> BridgeResult<Vec<CaptureSessionMeta>> {
        self.call("sessions_list")?;
        Ok(Vec::new())
    }
    fn sessions_save(&self, _name: String) -> BridgeResult<CaptureSessionMeta> {
        self.call("sessions_save")?;
        Err(BridgeError::Internal(
            "MockBridge does not store sessions".into(),
        ))
    }
    fn sessions_get(&self, _id: String) -> BridgeResult<Value> {
        self.call("sessions_get")?;
        Err(not_found("Session"))
    }
    fn sessions_delete(&self, _id: String) -> BridgeResult<()> {
        self.call("sessions_delete")
    }
    fn sessions_import(&self, _bytes: Vec<u8>) -> BridgeResult<CaptureSessionMeta> {
        self.call("sessions_import")?;
        Err(BridgeError::Internal(
            "MockBridge does not store sessions".into(),
        ))
    }
    fn sessions_export(&self, _id: String) -> BridgeResult<ExportPayload> {
        self.call("sessions_export")?;
        Err(not_found("Session"))
    }
    fn workspaces_list(&self) -> BridgeResult<WorkspaceList> {
        self.call("workspaces_list")?;
        Ok(WorkspaceList {
            active_id: None,
            workspaces: Vec::new(),
        })
    }
    fn workspaces_save(&self, _id: Option<String>, _name: String) -> BridgeResult<WorkspaceList> {
        self.call("workspaces_save")?;
        Ok(WorkspaceList {
            active_id: None,
            workspaces: Vec::new(),
        })
    }
    fn workspaces_load(&self, _id: String) -> BridgeResult<WorkspaceList> {
        self.call("workspaces_load")?;
        Err(not_found("Workspace"))
    }
    fn workspaces_rename(&self, _id: String, _name: String) -> BridgeResult<WorkspaceList> {
        self.call("workspaces_rename")?;
        Err(not_found("Workspace"))
    }
    fn workspaces_delete(&self, _id: String) -> BridgeResult<WorkspaceList> {
        self.call("workspaces_delete")?;
        Ok(WorkspaceList {
            active_id: None,
            workspaces: Vec::new(),
        })
    }
    fn devices_inventory(&self) -> BridgeResult<DeviceInventory> {
        self.call("devices_inventory")?;
        Err(BridgeError::Unavailable(
            "MockBridge has no device inventory".into(),
        ))
    }
    fn devices_watch(&self, _enabled: bool) -> BridgeResult<()> {
        self.call("devices_watch")
    }
    fn devices_list(&self, _options: Value) -> BridgeResult<Value> {
        self.call("devices_list")?;
        Ok(Value::Null)
    }
    fn devices_connect(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_connect")?;
        Ok(Value::Null)
    }
    fn devices_disconnect(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_disconnect")?;
        Ok(Value::Null)
    }
    fn devices_revert_all(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_revert_all")?;
        Ok(Value::Null)
    }
    fn devices_set_options(&self, _patch: Value) -> BridgeResult<Value> {
        self.call("devices_set_options")?;
        Ok(Value::Null)
    }
    fn devices_action(&self, _action: Value) -> BridgeResult<Value> {
        self.call("devices_action")?;
        Ok(Value::Null)
    }
    fn devices_confirm_user_cert(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_confirm_user_cert")?;
        Ok(Value::Null)
    }
    fn devices_reopen_cert_installer(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_reopen_cert_installer")?;
        Ok(Value::Null)
    }
    fn devices_start_adb_pairing(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_start_adb_pairing")?;
        Ok(Value::Null)
    }
    fn devices_cancel_adb_pairing(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_cancel_adb_pairing")?;
        Ok(Value::Null)
    }
    fn devices_setup_site(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_setup_site")?;
        Ok(Value::Null)
    }
    fn devices_reboot_simulator(&self, _input: Value) -> BridgeResult<Value> {
        self.call("devices_reboot_simulator")?;
        Ok(serde_json::json!({ "message": "Simulator rebooted." }))
    }
    fn device_catalog(&self) -> BridgeResult<DeviceCatalog> {
        self.call("device_catalog")?;
        Ok(self.inner.lock().device_catalog.clone())
    }
    fn device_apps(&self, device_id: String) -> BridgeResult<Vec<DeviceApp>> {
        self.call("device_apps")?;
        Ok(self
            .inner
            .lock()
            .device_apps
            .get(&device_id)
            .cloned()
            .unwrap_or_default())
    }
    fn device_perform(
        &self,
        device_id: String,
        action: DeviceAction,
    ) -> BridgeResult<ActionOutcome> {
        self.call("device_perform")?;
        action
            .validate()
            .map_err(|e| BridgeError::Validation(e.to_string()))?;
        let message = format!("{} done", action.label());
        self.inner.lock().device_actions.push((device_id, action));
        Ok(ActionOutcome::message(message))
    }
    fn device_media(
        &self,
        _device_id: Option<String>,
        _limit: usize,
    ) -> BridgeResult<Vec<DeviceMedia>> {
        self.call("device_media")?;
        Ok(Vec::new())
    }
    fn device_activity(
        &self,
        device_id: Option<String>,
        limit: usize,
    ) -> BridgeResult<Vec<ActivityEntry>> {
        self.call("device_activity")?;
        Ok(self
            .inner
            .lock()
            .device_features
            .activity
            .iter()
            .filter(|e| device_id.as_ref().is_none_or(|id| &e.device_id == id))
            .take(limit)
            .cloned()
            .collect())
    }
    fn device_logs(&self, _device_id: String, query: LogQuery) -> BridgeResult<LogBatch> {
        self.call("device_logs")?;
        let inner = self.inner.lock();
        let lines = inner
            .device_features
            .logs
            .as_ref()
            .ok_or_else(|| not_supported("device logs"))?;
        let matched: Vec<LogLine> = lines
            .iter()
            .filter(|l| query.after.is_none_or(|after| l.seq > after))
            .filter(|l| l.level >= query.min_level)
            .filter(|l| {
                query
                    .text
                    .as_ref()
                    .is_none_or(|t| l.message.to_lowercase().contains(&t.to_lowercase()))
            })
            .take(query.limit)
            .cloned()
            .collect();
        let cursor = matched
            .last()
            .map(|l| l.seq)
            .or(query.after)
            .unwrap_or_default();
        Ok(LogBatch {
            lines: matched,
            cursor,
            streaming: true,
        })
    }
    fn device_files(
        &self,
        _device_id: String,
        _bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<Vec<FileEntry>> {
        self.call("device_files")?;
        let inner = self.inner.lock();
        if inner.device_features.files.is_empty() {
            return Err(not_supported("app storage"));
        }
        Ok(inner
            .device_features
            .files
            .get(path.as_str())
            .cloned()
            .unwrap_or_default())
    }
    fn device_read_file(
        &self,
        _device_id: String,
        _bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<FileContents> {
        self.call("device_read_file")?;
        self.inner
            .lock()
            .device_features
            .previews
            .get(path.as_str())
            .cloned()
            .ok_or_else(|| BridgeError::NotFound(format!("No file at {}", path.as_str())))
    }
    fn device_view_tree(&self, _device_id: String) -> BridgeResult<ViewTree> {
        self.call("device_view_tree")?;
        self.inner
            .lock()
            .device_features
            .view_tree
            .clone()
            .ok_or_else(|| not_supported("view inspection"))
    }
    fn device_frame(&self, _device_id: String) -> BridgeResult<PathBuf> {
        self.call("device_frame")?;
        self.inner
            .lock()
            .device_features
            .frame
            .clone()
            .ok_or_else(|| not_supported("screen mirroring"))
    }
    fn device_input_support(&self, device_id: String) -> BridgeResult<InputSupport> {
        self.call("device_input_support")?;
        let inner = self.inner.lock();
        inner
            .device_features
            .input_by_device
            .get(&device_id)
            .or(inner.device_features.input.as_ref())
            .cloned()
            .ok_or_else(|| not_supported("touch and typing"))
    }
    fn device_input(&self, device_id: String, command: InputCommand) -> BridgeResult<()> {
        self.call("device_input")?;
        let mut inner = self.inner.lock();
        let support = inner
            .device_features
            .input_by_device
            .get(&device_id)
            .or(inner.device_features.input.as_ref())
            .cloned();
        match support {
            Some(InputSupport::Ready) => {
                inner.device_inputs.push((device_id, command));
                Ok(())
            }
            Some(InputSupport::ViewOnly { reason }) => Err(BridgeError::Conflict(reason)),
            None => Err(not_supported("touch and typing")),
        }
    }
    fn device_profile(&self, _device_id: String, _app_id: String) -> BridgeResult<ProfileSample> {
        self.call("device_profile")?;
        let mut inner = self.inner.lock();
        let samples = &inner.device_features.profile;
        if samples.is_empty() {
            return Err(not_supported("app performance"));
        }
        let sample = samples[inner.profile_reads % samples.len()];
        inner.profile_reads += 1;
        Ok(sample)
    }
    fn tool_reports(&self) -> BridgeResult<Vec<ToolReport>> {
        self.call("tool_reports")?;
        Ok(self.inner.lock().device_features.tools.clone())
    }
    fn install_tool(&self, tool: Tool) -> BridgeResult<InstallOutcome> {
        self.call("install_tool")?;
        let mut inner = self.inner.lock();
        if let Some(error) = inner.device_features.install_error.clone() {
            return Err(BridgeError::Internal(error));
        }
        let report = inner
            .device_features
            .tools
            .iter_mut()
            .find(|r| r.tool == tool);
        let outcome = match report.as_ref().and_then(|r| r.plan.clone()) {
            Some(InstallPlan::Page(url)) => InstallOutcome::OpenPage(url),
            Some(InstallPlan::SystemDialog(_)) => InstallOutcome::FollowTheWindow,
            _ => InstallOutcome::Installed,
        };
        if let (Some(report), InstallOutcome::Installed) = (report, &outcome) {
            report.state = ToolState::Ready;
            report.plan = None;
        }
        inner.installed_tools.push(tool);
        Ok(outcome)
    }
    fn mcp_status(&self) -> BridgeResult<McpStatus> {
        self.call("mcp_status")?;
        Ok(self.inner.lock().mcp.clone())
    }
    fn mcp_set_enabled(&self, enabled: bool) -> BridgeResult<McpStatus> {
        self.call("mcp_set_enabled")?;
        let status = {
            let mut inner = self.inner.lock();
            inner.mcp.enabled = enabled;
            inner.mcp.running = enabled;
            inner.mcp.clone()
        };
        self.emit(UiEvent::McpStatusChanged(status.clone()));
        Ok(status)
    }
    fn mcp_rotate_token(&self) -> BridgeResult<McpStatus> {
        self.call("mcp_rotate_token")?;
        Ok(self.inner.lock().mcp.clone())
    }
    fn mcp_forget_redirect(&self, target: String) -> BridgeResult<McpStatus> {
        self.call("mcp_forget_redirect")?;
        let mut inner = self.inner.lock();
        inner.mcp.redirect_approvals.retain(|t| *t != target);
        Ok(inner.mcp.clone())
    }
    fn mcp_copy_config(&self) -> BridgeResult<String> {
        self.call("mcp_copy_config")?;
        Ok("{}".into())
    }
    fn export_record(&self, id: String, kind: ExportKind) -> BridgeResult<ExportPayload> {
        self.call("export_record")?;
        let inner = self.inner.lock();
        if let Some(record) = inner.details.get(&id)
            && let Some(fmt) = match kind {
                ExportKind::Curl => Some("curl"),
                ExportKind::Request => Some("request"),
                ExportKind::Response => Some("response"),
                ExportKind::SseEvents => Some("events"),
                ExportKind::Redacted | ExportKind::Fixture => None,
            }
        {
            let include_metadata = inner.snapshot.settings.settings.export_include_metadata;
            let exported = streamglass_core::export_record_data(record, fmt, include_metadata)
                .map_err(|e| BridgeError::Validation(e.to_string()))?;
            return Ok(ExportPayload {
                suggested_name: exported.filename,
                mime: exported.content_type.into(),
                bytes: exported.text.into_bytes(),
            });
        }
        Ok(ExportPayload {
            suggested_name: format!("{id}-{kind:?}.txt").to_lowercase(),
            mime: "text/plain".into(),
            bytes: Vec::new(),
        })
    }
    fn export_bundle(
        &self,
        ids: Vec<String>,
        kind: Option<ExportKind>,
    ) -> BridgeResult<ExportPayload> {
        self.call("export_bundle")?;
        let only =
            match kind {
                Some(kind) => Some(kind.bundle_format().ok_or_else(|| {
                    BridgeError::Validation("This format can't be bundled".into())
                })?),
                None => None,
            };
        let inner = self.inner.lock();
        let records: Vec<CaptureRecord> = ids
            .iter()
            .filter_map(|id| inner.details.get(id).cloned())
            .collect();
        let include_metadata = inner.snapshot.settings.settings.export_include_metadata;
        let bundle =
            streamglass_core::export_record_bundle_formats(&records, only, include_metadata)
                .map_err(|e| BridgeError::Validation(e.to_string()))?;
        Ok(ExportPayload {
            suggested_name: bundle.filename,
            mime: "application/zip".into(),
            bytes: bundle.bytes,
        })
    }
    fn export_all(&self) -> BridgeResult<ExportPayload> {
        self.call("export_all")?;
        Ok(ExportPayload {
            suggested_name: "streamglass-captures.json".into(),
            mime: "application/json".into(),
            bytes: b"[]".to_vec(),
        })
    }
    fn curl_command(&self, id: String) -> BridgeResult<String> {
        self.call("curl_command")?;
        let inner = self.inner.lock();
        let row = inner
            .snapshot
            .records
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| not_found("Record"))?;
        Ok(format!(
            "curl -X {} '{}'",
            row.method,
            row.url.replace('\'', "'\\''")
        ))
    }
}

fn kind_name(kind: RuleKind) -> &'static str {
    match kind {
        RuleKind::Breakpoints => "breakpoints",
        RuleKind::Scripts => "scripts",
    }
}

/// Synthetic `StateRow` builder for tests and previews (never real captures).
#[must_use]
pub fn synthetic_row(id: &str, method: &str, url: &str, started_at: f64) -> StateRow {
    StateRow {
        id: id.to_string(),
        seq: None,
        url: url.to_string(),
        method: method.to_string(),
        status_code: Some(200),
        device: "127.0.0.1".into(),
        started_at,
        ended_at: Some(started_at + 0.05),
        duration_ms: Some(50.0),
        state: "complete".into(),
        event_count: 0,
        error: None,
        interruption_reason: None,
        kind: "request".into(),
        is_encrypted: None,
        ssl_inspected: None,
        host: None,
        port: None,
        application: None,
        client_is_local: Some(true),
        pinned: false,
        saved: false,
        annotation: None,
        tls_failure: None,
        device_id: None,
        device_name: None,
        is_sse: false,
        server_ms: Some(30.0),
        device_platform: None,
        sse_status: None,
        assertion_summary: None,
        rev: 1,
        request_content_type: String::new(),
        response_content_type: "application/json".into(),
        has_json_events: false,
        fields: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock() -> MockBridge {
        let snapshot = EngineSnapshot {
            settings: Arc::new(SettingsSnapshot {
                proxy_running: true,
                ..Default::default()
            }),
            records: shared_rows([
                synthetic_row("a", "GET", "https://api.example.com/v1/items", 2.0),
                synthetic_row("b", "POST", "http://example.test/login", 1.0),
            ]),
            ..Default::default()
        };
        MockBridge::new(std::env::temp_dir()).with_snapshot(snapshot)
    }

    #[test]
    fn operations_list_is_unique_and_complete() {
        let mut seen = HashSet::new();
        for op in BRIDGE_OPERATIONS {
            assert!(seen.insert(*op), "duplicate {op}");
        }
        assert_eq!(BRIDGE_OPERATIONS.len(), 91);
    }

    #[test]
    fn default_decode_methods_validate_missing_records_and_gates() {
        let bridge = mock();
        assert!(matches!(
            bridge.decode_record("missing", None),
            Err(BridgeError::NotFound(_))
        ));
        assert!(matches!(
            bridge.decode_pending_gate("missing", None),
            Err(BridgeError::NotFound(_))
        ));
        let parsed = parse_codec_decode(serde_json::json!({
            "codecId": "c1",
            "body": "hello",
            "editable": true,
            "warning": ""
        }))
        .unwrap();
        assert_eq!(parsed.codec_id, "c1");
        assert_eq!(parsed.body, "hello");
        assert!(parsed.editable);
    }

    #[test]
    fn mock_pushes_events_and_coalesces_state() {
        let bridge = mock();
        let (sink, rx) = ui_event_channel();
        bridge.subscribe(sink);
        bridge.toggle_capture().unwrap();
        bridge.pin_record("a".into(), true).unwrap();
        let events = rx.drain();
        assert_eq!(events.len(), 1, "two StateUpdated events coalesce");
        let UiEvent::StateUpdated(snapshot) = &events[0] else {
            panic!("expected state");
        };
        assert!(snapshot.settings.settings.capture_paused);
        assert!(snapshot.records[0].pinned);
        assert_eq!(
            bridge.calls(),
            ["subscribe", "toggle_capture", "pin_record"]
        );
    }

    #[test]
    fn try_drain_reports_disconnect_once_empty() {
        let (sink, rx) = ui_event_channel();
        assert!(sink.send(UiEvent::Toast(Toast::new("hello"))));
        drop(sink);
        assert_eq!(rx.try_drain().map(|v| v.len()), Some(1));
        assert_eq!(rx.try_drain(), None);
    }

    #[test]
    fn mock_delete_clear_and_errors_do_not_bump_revision() {
        let bridge = mock();
        let (sink, rx) = ui_event_channel();
        bridge.subscribe(sink);
        bridge.pin_record("a".into(), true).unwrap();
        assert_eq!(
            bridge.clear_captures(None).unwrap(),
            1,
            "pinned records survive"
        );
        assert_eq!(bridge.delete_records(vec!["a".into()]).unwrap(), 1);
        let _ = rx.drain();
        let rev_before = bridge.snapshot().unwrap().revision;
        assert_eq!(
            bridge.pin_record("zzz".into(), true),
            Err(not_found("Record"))
        );
        assert_eq!(bridge.snapshot().unwrap().revision, rev_before);
        assert!(
            rx.drain().is_empty(),
            "NotFound must not broadcast StateUpdated"
        );
        bridge.fail_next(BridgeError::Unavailable("down".into()));
        assert!(matches!(
            bridge.snapshot(),
            Err(BridgeError::Unavailable(_))
        ));
        assert!(bridge.snapshot().is_ok());
        assert!(matches!(
            bridge.save_rules(RuleKind::Breakpoints, Vec::new(), 99),
            Err(BridgeError::Conflict(_))
        ));
    }

    struct CountingWaker(AtomicUsize);

    impl std::task::Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll_wait(rx: &UiEventReceiver, waker: &Waker) -> Poll<()> {
        let mut cx = Context::from_waker(waker);
        Pin::new(&mut rx.wait()).poll(&mut cx)
    }

    #[test]
    fn pump_wait_sleeps_until_the_engine_sends() {
        let (sink, rx) = ui_event_channel();
        let counter = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));

        assert!(poll_wait(&rx, &waker).is_pending(), "idle: nothing to do");
        assert_eq!(counter.0.load(Ordering::SeqCst), 0, "idle never self-wakes");

        assert!(sink.send(UiEvent::ConnectionRestored));
        assert_eq!(counter.0.load(Ordering::SeqCst), 1, "send wakes the pump");
        assert!(poll_wait(&rx, &waker).is_ready());
        assert_eq!(rx.drain(), vec![UiEvent::ConnectionRestored]);
        assert!(
            poll_wait(&rx, &waker).is_pending(),
            "the signal is consumed by the wait that observed it"
        );
    }

    #[test]
    fn pump_wait_does_not_lose_a_signal_sent_before_polling() {
        let (sink, rx) = ui_event_channel();
        let waker = Waker::from(Arc::new(CountingWaker(AtomicUsize::new(0))));
        assert!(sink.send(UiEvent::ConnectionRestored));
        assert!(sink.send(UiEvent::ConnectionLost("x".into())));
        assert!(poll_wait(&rx, &waker).is_ready());
        // Both queued events are still delivered by the single wake.
        assert_eq!(rx.drain().len(), 2);
        assert!(poll_wait(&rx, &waker).is_pending());
    }

    #[test]
    fn pump_wait_wakes_when_the_last_sink_is_dropped() {
        let (sink, rx) = ui_event_channel();
        let clone = sink.clone();
        let counter = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        assert!(poll_wait(&rx, &waker).is_pending());
        drop(sink);
        assert!(!rx.senders_gone(), "a clone is still alive");
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
        drop(clone);
        assert!(rx.senders_gone());
        assert_eq!(
            counter.0.load(Ordering::SeqCst),
            1,
            "disconnect wakes the pump"
        );
        assert!(poll_wait(&rx, &waker).is_ready());
        assert!(
            rx.try_drain().is_none(),
            "disconnected and empty ends the pump"
        );
    }

    #[test]
    fn pump_wait_wakes_across_threads() {
        let (sink, rx) = ui_event_channel();
        let counter = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        assert!(poll_wait(&rx, &waker).is_pending());
        let handle = std::thread::spawn(move || {
            for _ in 0..50 {
                assert!(sink.send(UiEvent::ConnectionRestored));
            }
        });
        handle.join().unwrap();
        assert!(counter.0.load(Ordering::SeqCst) >= 1);
        assert!(poll_wait(&rx, &waker).is_ready());
        // Burst of 50 identical sends coalesces to what the receiver keeps per drain.
        assert!(!rx.drain().is_empty());
    }

    #[test]
    fn toast_icon_rules_and_defaults() {
        assert_eq!(
            Toast::default(),
            Toast {
                message: String::new(),
                icon: ToastIcon::Shield,
                action: None
            }
        );
        assert_eq!(Toast::new("2 requests deleted").icon, ToastIcon::Deleted);
        assert_eq!(Toast::new("Copied api.example.com").icon, ToastIcon::Copied);
        assert_eq!(Toast::new("SSL inspection enabled").icon, ToastIcon::Shield);
        assert_eq!(ApprovalKind::Response.label(), "Changes responses");
        assert_eq!(ToolId::ALL.len(), 19);
    }

    #[test]
    fn pressing_install_marks_the_tool_ready_and_a_page_install_changes_nothing() {
        use streamglass_platform::tooling::{InstallFacts, install_plan};
        let facts = |brew: bool| InstallFacts {
            brew: brew.then(|| "/opt/homebrew/bin/brew".to_string()),
            command_line_tools: true,
        };
        let report = |tool: Tool, brew: bool| ToolReport {
            tool,
            state: ToolState::Missing,
            plan: Some(install_plan(tool, &facts(brew))),
        };
        let bridge =
            MockBridge::new(std::env::temp_dir()).with_device_features(MockDeviceFeatures {
                tools: vec![
                    report(Tool::AndroidTools, true),
                    report(Tool::AppleTools, true),
                ],
                ..MockDeviceFeatures::default()
            });
        assert_eq!(
            bridge.install_tool(Tool::AndroidTools).unwrap(),
            InstallOutcome::Installed
        );
        assert!(matches!(
            bridge.install_tool(Tool::AppleTools).unwrap(),
            InstallOutcome::OpenPage(_)
        ));
        let after = bridge.tool_reports().unwrap();
        assert_eq!(after[0].state, ToolState::Ready);
        assert_eq!(after[1].state, ToolState::Missing);
        assert_eq!(
            bridge.installed_tools(),
            [Tool::AndroidTools, Tool::AppleTools]
        );
    }

    #[test]
    fn a_failed_install_surfaces_its_plain_reason() {
        let bridge =
            MockBridge::new(std::env::temp_dir()).with_device_features(MockDeviceFeatures {
                install_error: Some("Installing Android tools did not work.".into()),
                ..MockDeviceFeatures::default()
            });
        let error = bridge.install_tool(Tool::AndroidTools).unwrap_err();
        assert!(error.to_string().contains("did not work"));
    }
}
