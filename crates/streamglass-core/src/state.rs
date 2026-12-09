//! Authoritative in-memory `EngineState` behind `parking_lot::RwLock`.
//!
//! Owns retained captures, retention eviction (preserving pinned records; never truncating
//! forwarded data), state/rules/traffic/productivity/content revisions, `etag`/`since` serialized
//! row delta cache, compact detail views, `mcpTlsBaseline` CAS, and atomic workspace save/load.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Duration;

use bytes::Bytes;
use flate2::Crc;
use parking_lot::RwLock;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::body_store::{
    self, BodySide, hydrate_message_from_disk, load_message_full_body, load_message_raw_body,
    load_spilled_event_by_seq, load_spilled_events, load_spilled_events_page,
    read_body_range_from_file, remove_record_spill_files, remove_spill_files_for_id,
};
use crate::codecs;
use crate::custom_fields::CustomFieldEngine;
use crate::lan_guard::{self, DEVICE_TTL_SECONDS, LanGuard};
use crate::models::{
    self, ApplicationInfo, CaptureAnnotation, CaptureRecord, CodecProfile, CoreError,
    CustomFieldScriptRunner, ENDED_STATES, HttpMessage, INSPECTED_MIB_RANGE, LanPendingRequest,
    MAX_CAPTURE, MAX_INSPECTED_RECORDS, MAX_LIMITED_BYTES, MAX_PINNED_BYTES, MAX_RECORDS,
    MAX_RULE_BUNDLE_FILES, MAX_RULES, MapLocalRule, PendingGate, ProductivityConfig,
    RULE_BUNDLE_FORMAT, RULE_BUNDLE_VERSION, RevisionConflict, Rule, RuleFolder, RuleImportSummary,
    SavedFilter, ScenarioConfig, ScenariosSection, SearchCondition, Settings, SettingsUpdate,
    SseEvent, SseStatus, TlsFailureInfo, TrafficRulesConfig, TrafficToolsSummary,
    WorkspaceSnapshot,
};
use crate::productivity::{self, RecordAnalysis, RecordFacts};
use crate::published::PublishedConfig;
use crate::record_order::RecordOrder;
use crate::scenarios;
use crate::search::{SearchCache, SearchMode, SearchResult, SearchScope};
use crate::storage::{self, LazyPayload, PersistedConfig, RecordWrite, Storage};

/// Thread-safe shared engine state handle used by proxy, API, MCP, and UI crates.
pub type SharedEngineState = Arc<RwLock<EngineState>>;

/// Retention limits governing eviction thresholds for limited and inspected captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionLimits {
    pub limited_records: usize,
    pub limited_bytes: usize,
    pub inspected_records: usize,
}

impl Default for RetentionLimits {
    fn default() -> Self {
        Self {
            limited_records: MAX_RECORDS,
            limited_bytes: MAX_LIMITED_BYTES,
            inspected_records: MAX_INSPECTED_RECORDS,
        }
    }
}

/// `started_at` ordered with [`f64::total_cmp`] so it can key an ordered set.
#[derive(Debug, Clone, Copy)]
struct StartedKey(f64);

impl PartialEq for StartedKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == Ordering::Equal
    }
}

impl Eq for StartedKey {}

impl PartialOrd for StartedKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StartedKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Eviction order: oldest `started_at` first, ties broken by record id.
type EvictKey = (StartedKey, String);

#[derive(Debug, Clone)]
struct RetentionGroup {
    ids: HashMap<String, Option<EvictKey>>,
    size: usize,
    evictable: BTreeSet<EvictKey>,
}

impl RetentionGroup {
    fn new() -> Self {
        Self {
            ids: HashMap::new(),
            size: 0,
            evictable: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct RetentionIndex {
    key: Vec<String>,
    patterns: Vec<Regex>,
    limited: RetentionGroup,
    inspected: RetentionGroup,
}

#[derive(Debug, Clone)]
struct StateRowsCache {
    revision: u64,
    order: Vec<String>,
    rows: HashMap<String, (String, u64)>,
    icons: (String, u64),
}

/// Settings plus runtime proxy status (`/api/state` `settings`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsSnapshot {
    #[serde(flatten)]
    pub settings: Settings,
    pub proxy_running: bool,
    #[serde(default)]
    pub proxy_error: String,
}

/// Cached shared configuration slices for desktop snapshots; unchanged sections reuse their `Arc`.
#[derive(Debug, Clone)]
pub struct SnapshotConfig {
    pub settings: Arc<SettingsSnapshot>,
    pub rules: Arc<Vec<Rule>>,
    pub folders: Arc<Vec<RuleFolder>>,
    pub traffic_tools: Arc<TrafficToolsSummary>,
    pub scenarios: Arc<Vec<ScenarioConfig>>,
    pub saved_filters: Arc<Vec<SavedFilter>>,
}

#[derive(Debug, Clone)]
struct SnapshotConfigCache {
    config_revision: u64,
    settings_revision: u64,
    rules_revision: u64,
    folders_revision: u64,
    traffic_tools_revision: u64,
    scenarios_revision: u64,
    productivity_revision: u64,
    parts: SnapshotConfig,
}

#[derive(Debug, Clone)]
struct CachedSnapshotRow {
    row: Arc<StateRow>,
    started_key: StartedKey,
    icon_app_id: Option<String>,
    /// Index in `ordered_rows`; shared with the matching [`OrderSlot`] so a reorder can set it
    /// while walking `order_set` without hashing every id.
    pos: Arc<AtomicUsize>,
}

/// Value of `SnapshotRowsCache::order_set`: the row and its position slot, reachable in order.
#[derive(Debug, Clone)]
struct OrderSlot {
    row: Arc<StateRow>,
    pos: Arc<AtomicUsize>,
}

#[derive(Debug, Clone)]
struct SnapshotRowsCache {
    revision: u64,
    rows: HashMap<String, CachedSnapshotRow>,
    /// Ascending `(StartedKey(started_at), id)`; reversed iteration is newest-first.
    order_set: BTreeMap<(StartedKey, String), OrderSlot>,
    ordered_rows: Arc<Vec<Arc<StateRow>>>,
    /// Per `app_id`, records contributing a non-empty icon ordered by `(StartedKey, id)`.
    /// The last entry is the newest record and wins the icon for that `app_id`.
    app_icon_sources: HashMap<String, BTreeSet<(StartedKey, String)>>,
    app_icons: Arc<HashMap<String, String>>,
}

/// Counts of assertion outcomes displayed per capture row.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct AssertionSummaryCounts {
    pub pass: usize,
    pub fail: usize,
    pub pending: usize,
    pub unknown: usize,
}

/// Live pending breakpoint entry holding the serializable gate plus the pre-edit original value.
#[derive(Debug, Clone)]
pub struct LivePendingGate {
    pub gate: PendingGate,
    pub original: Value,
    pub resolved: bool,
}

/// Folder create/patch input (`POST /api/folders`, `PATCH /api/folders/{id}`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FolderMutation {
    pub name: Option<String>,
    pub kind: Option<String>,
    pub parent_id: Option<Option<String>>,
    pub enabled: Option<bool>,
    pub expanded: Option<bool>,
    pub order: Option<f64>,
}

/// Outcome returned by [`EngineState::update_settings`] so the runtime can apply side effects
/// (restarting the listener, interrupting newly inspected tunnels, closing revoked LAN clients).
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsUpdateOutcome {
    pub settings: Settings,
    pub listener_changed: bool,
    pub proxy_enabled_changed: bool,
    pub tls_domains_changed: bool,
    pub capture_paused_changed: bool,
    pub removed_lan_devices: Vec<String>,
    pub closed_connection_ids: Vec<String>,
}

/// Serialized table row emitted in `/api/state` and WebSocket snapshots (`service.py:487-511`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StateRow {
    pub id: String,
    /// Sequential request number (`CaptureRecord::seq`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    pub url: String,
    pub method: String,
    pub status_code: Option<u16>,
    pub device: String,
    pub started_at: f64,
    pub ended_at: Option<f64>,
    pub duration_ms: Option<f64>,
    pub state: String,
    pub event_count: u64,
    pub error: Option<String>,
    pub interruption_reason: Option<String>,
    pub kind: String,
    pub is_encrypted: Option<bool>,
    pub ssl_inspected: Option<bool>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub application: Option<ApplicationInfo>,
    pub client_is_local: Option<bool>,
    pub pinned: bool,
    /// In the sidebar's Saved list (`CaptureRecord::saved`).
    #[serde(default)]
    pub saved: bool,
    pub annotation: Option<CaptureAnnotation>,
    pub tls_failure: Option<TlsFailureInfo>,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    #[serde(rename = "isSSE")]
    pub is_sse: bool,
    pub server_ms: Option<f64>,
    pub device_platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sse_status: Option<SseStatus>,
    pub assertion_summary: Option<AssertionSummaryCounts>,
    pub rev: u64,
    pub request_content_type: String,
    pub response_content_type: String,
    pub has_json_events: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fields: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SummarySettings<'a> {
    #[serde(flatten)]
    settings: &'a Settings,
    proxy_running: bool,
    proxy_error: &'a str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProductivitySummary {
    revision: u64,
    fields: usize,
    assertions: usize,
    replay_running: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StateSummaryPayload<'a> {
    settings: SummarySettings<'a>,
    lan_requests: Vec<LanPendingRequest>,
    lan_device_ttl_seconds: u64,
    rules: &'a [Rule],
    rules_revision: u64,
    folders: &'a [RuleFolder],
    traffic_tools: TrafficToolsSummary,
    traffic_tools_revision: u64,
    pending: Vec<PendingGate>,
    productivity: ProductivitySummary,
}

/// A capture record normalized and serialized by [`EngineState::prepare_record`], ready for
/// [`EngineState::save_prepared`].
#[derive(Debug)]
pub struct PreparedRecord {
    record: CaptureRecord,
    /// The record's `storage_payload_json()`, serialized or counted.
    payload: PreparedPayload,
    /// `events` holds the JSON of `record.events[events_from..]`.
    events_from: usize,
    events: Vec<String>,
}

/// The storage payload of a [`PreparedRecord`].
#[derive(Debug)]
enum PreparedPayload {
    /// The serialized JSON.
    Eager(String),
    /// Only its exact length is known; the writer thread serializes `snapshot`.
    Counted {
        len: usize,
        snapshot: Box<CaptureRecord>,
    },
}

impl PreparedPayload {
    fn len(&self) -> usize {
        match self {
            Self::Eager(json) => json.len(),
            Self::Counted { len, .. } => *len,
        }
    }
}

/// Bodies and previews of at least this many bytes are counted instead of serialized while a
/// record is prepared; the writer thread serializes them later. Smaller records are cheaper to
/// serialize than to copy.
const COUNTED_PAYLOAD_MIN_TEXT: usize = 8 * 1024;

fn message_text_bytes(message: Option<&HttpMessage>) -> usize {
    message.map_or(0, |m| {
        m.body.len() + m.body_base64.len() + m.body_preview.as_ref().map_or(0, String::len)
    })
}

impl PreparedRecord {
    /// The normalized record that will be saved.
    #[must_use]
    pub fn record(&self) -> &CaptureRecord {
        &self.record
    }
}

/// Authoritative in-memory streamglass engine state and caches.
pub struct EngineState {
    pub storage: Storage,
    pub management_port: u16,
    pub settings: Settings,
    pub settings_revision: u64,
    pub lan_guard: LanGuard,
    pub rules: Vec<Rule>,
    pub rules_revision: u64,
    pub folders: Vec<RuleFolder>,
    pub folders_revision: u64,
    pub traffic_tools: TrafficRulesConfig,
    pub traffic_tools_revision: u64,
    pub scenarios: Vec<ScenarioConfig>,
    pub scenarios_revision: u64,
    pub scenario_used: HashSet<String>,
    pub codecs: Vec<CodecProfile>,
    /// Session-only AES keys; never persisted to SQLite or exported in workspaces.
    pub codec_keys: HashMap<String, String>,
    pub productivity: ProductivityConfig,
    pub productivity_revision: u64,
    /// Monotonic revision bumped when retained capture records/annotations/pins mutate.
    pub content_revision: u64,
    /// Process-lifetime revision bumped by every `changed()`.
    pub revision: u64,
    pub instance: String,
    pub records: HashMap<String, CaptureRecord>,
    /// Insertion order of `records` (preserved for `/api/search` ordering).
    pub record_order: RecordOrder,
    pub record_sizes: HashMap<String, usize>,
    pub event_rows: HashMap<String, (usize, usize)>,
    pub record_revs: HashMap<String, u64>,
    pub json_event_cache: HashMap<String, (usize, bool)>,
    pub assertion_summaries: HashMap<String, AssertionSummaryCounts>,
    /// Cached custom-field display values keyed by record ID (populated by `custom_fields`).
    pub field_row_cache: HashMap<String, Vec<Value>>,
    pub field_engine: CustomFieldEngine,
    pub analysis_cache: HashMap<String, RecordFacts>,
    pub search_cache: SearchCache,
    pub pending: HashMap<String, LivePendingGate>,
    pub pending_order: Vec<String>,
    pub dirty: bool,
    pub proxy_running: bool,
    pub proxy_error: String,
    pub replay_running: bool,
    pub capture_epoch: u64,
    /// Next sequential request number for the ID column: one past the highest retained `seq`.
    next_record_seq: u64,
    /// Lock-free copy of the pause switch and rule lists for the proxy's per-request reads.
    published: Arc<PublishedConfig>,
    pending_closed_lan_connections: Vec<String>,
    retention_limits: RetentionLimits,
    retention: Option<RetentionIndex>,
    state_rows_cache: Option<StateRowsCache>,
    state_rows_dirty: Option<HashSet<String>>,
    snapshot_rows_cache: Option<SnapshotRowsCache>,
    snapshot_rows_dirty: HashSet<String>,
    snapshot_rows_removed: HashSet<String>,
    snapshot_rows_check_fields: bool,
    config_revision: u64,
    snapshot_config_cache: Option<SnapshotConfigCache>,
}

impl EngineState {
    /// Open `{data_dir}/captures.sqlite3`, load persisted config & live captures
    /// (`service.py:217-306`).
    pub fn open(
        data_dir: &Path,
        management_port: u16,
        default_proxy_port: Option<u16>,
    ) -> Result<Self, CoreError> {
        let storage = Storage::open(data_dir)?;
        Self::from_storage(storage, management_port, default_proxy_port)
    }

    /// Open an in-memory `EngineState` for isolated unit tests.
    pub fn open_in_memory(management_port: u16) -> Result<Self, CoreError> {
        let storage = Storage::open_in_memory()?;
        Self::from_storage(storage, management_port, None)
    }

    fn from_storage(
        mut storage: Storage,
        management_port: u16,
        default_proxy_port: Option<u16>,
    ) -> Result<Self, CoreError> {
        if let Some(p) = default_proxy_port
            && (p < 1024 || p == management_port)
        {
            return Err(CoreError::Validation(
                "STREAMGLASS_PROXY_PORT must be 1024..65535 and differ from the management port"
                    .to_string(),
            ));
        }

        let cfg = storage.load_config(default_proxy_port)?;
        let loaded = storage.load_live_captures()?;
        let _ = storage.cleanup_orphan_spill_files();

        let mut loaded_records = loaded.records;
        let record_sizes = loaded.record_sizes;
        let next_record_seq = renumber_loaded_seqs(&mut loaded_records);
        let mut records = HashMap::with_capacity(loaded_records.len());
        let mut record_order = RecordOrder::with_capacity(loaded_records.len());
        for rec in loaded_records {
            record_order.push(rec.id.clone());
            records.insert(rec.id.clone(), rec);
        }

        let instance = Uuid::new_v4().simple().to_string()[..8].to_string();
        let published = PublishedConfig::new(
            cfg.settings.capture_paused,
            cfg.settings.proxy_enabled,
            0,
            &cfg.rules,
            &cfg.traffic_tools,
            &cfg.scenarios,
            storage.backpressure(),
        );

        let mut field_engine = CustomFieldEngine::new();
        if !cfg.productivity.fields.is_empty() {
            for (id, rec) in &records {
                if rec.kind != "tunnel" {
                    field_engine.mark_dirty(id);
                }
            }
        }

        Ok(Self {
            storage,
            management_port,
            settings: cfg.settings,
            settings_revision: 0,
            lan_guard: LanGuard::new(),
            rules: cfg.rules,
            rules_revision: cfg.rules_revision,
            folders: cfg.folders,
            folders_revision: 0,
            traffic_tools: cfg.traffic_tools,
            traffic_tools_revision: cfg.traffic_tools_revision,
            scenarios: cfg.scenarios,
            scenarios_revision: 0,
            scenario_used: HashSet::new(),
            codecs: cfg.codecs,
            codec_keys: HashMap::new(),
            productivity: cfg.productivity,
            productivity_revision: 0,
            content_revision: 0,
            revision: 0,
            instance,
            records,
            record_order,
            record_sizes,
            event_rows: loaded.event_rows,
            record_revs: HashMap::new(),
            json_event_cache: HashMap::new(),
            assertion_summaries: HashMap::new(),
            field_row_cache: HashMap::new(),
            field_engine,
            analysis_cache: HashMap::new(),
            search_cache: SearchCache::default(),
            pending: HashMap::new(),
            pending_order: Vec::new(),
            dirty: false,
            proxy_running: false,
            proxy_error: String::new(),
            replay_running: false,
            capture_epoch: 0,
            next_record_seq,
            published,
            pending_closed_lan_connections: Vec::new(),
            retention_limits: RetentionLimits::default(),
            retention: None,
            state_rows_cache: None,
            state_rows_dirty: None,
            snapshot_rows_cache: None,
            snapshot_rows_dirty: HashSet::new(),
            snapshot_rows_removed: HashSet::new(),
            snapshot_rows_check_fields: false,
            config_revision: 0,
            snapshot_config_cache: None,
        })
    }

    /// Wrap this state in `Arc<RwLock<_>>` for sharing across runtime components.
    #[must_use]
    pub fn wrap_shared(self) -> SharedEngineState {
        Arc::new(RwLock::new(self))
    }

    /// Override retention limits (intended for tests verifying eviction thresholds).
    pub fn set_retention_limits(&mut self, limits: RetentionLimits) {
        self.retention_limits = limits;
    }

    /// Current retention limits for limited and inspected capture groups.
    #[must_use]
    pub fn retention_limits(&self) -> RetentionLimits {
        self.retention_limits
    }

    /// Directory under the application data dir holding spilled body and event files.
    #[must_use]
    pub fn bodies_dir(&self) -> &Path {
        self.storage.bodies_dir()
    }

    /// Remove orphan spill files not referenced by any live capture or saved session.
    pub fn cleanup_orphan_spill_files(&self) -> usize {
        self.storage.cleanup_orphan_spill_files()
    }

    /// Lazy-load the full decoded body bytes for a capture's request or response.
    ///
    /// When the body was spilled to disk (`bodyStored: true`), reads the raw wire bytes from
    /// `<data_dir>/bodies/<bodyFile>` and decodes `Content-Encoding` (`gzip`, `deflate`, `br`,
    /// `zstd`, or `identity`). For in-memory bodies, returns the retained body bytes.
    pub fn load_full_body(&self, record_id: &str, side: BodySide) -> Result<Bytes, CoreError> {
        let rec = self
            .records
            .get(record_id)
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        let msg = match side {
            BodySide::Request => rec.request.as_ref(),
            BodySide::Response => rec.response.as_ref(),
        }
        .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        load_message_full_body(Some(self.storage.bodies_dir()), msg)
    }

    /// Lazy-load the raw wire bytes for a capture's request or response.
    pub fn load_raw_body(&self, record_id: &str, side: BodySide) -> Result<Bytes, CoreError> {
        let rec = self
            .records
            .get(record_id)
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        let msg = match side {
            BodySide::Request => rec.request.as_ref(),
            BodySide::Response => rec.response.as_ref(),
        }
        .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        load_message_raw_body(Some(self.storage.bodies_dir()), msg)
    }

    /// Read a byte range `[offset, offset + len)` from the raw wire body of a capture.
    pub fn read_raw_body_range(
        &self,
        record_id: &str,
        side: BodySide,
        offset: u64,
        len: usize,
    ) -> Result<Bytes, CoreError> {
        let rec = self
            .records
            .get(record_id)
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        let msg = match side {
            BodySide::Request => rec.request.as_ref(),
            BodySide::Response => rec.response.as_ref(),
        }
        .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        if let Some(rel) = msg.body_file.as_deref().filter(|s| !s.is_empty()) {
            return read_body_range_from_file(self.storage.bodies_dir(), rel, offset, len);
        }
        let full = load_message_raw_body(Some(self.storage.bodies_dir()), msg)?;
        let start = (offset as usize).min(full.len());
        let end = start.saturating_add(len).min(full.len());
        Ok(full.slice(start..end))
    }

    /// Lazy-load the full decoded body as UTF-8 text (lossy for binary payloads).
    pub fn load_full_body_text(
        &self,
        record_id: &str,
        side: BodySide,
    ) -> Result<String, CoreError> {
        let decoded = self.load_full_body(record_id, side)?;
        Ok(body_store::bytes_to_utf8_lossy(&decoded))
    }

    /// Return a cloned [`CaptureRecord`] with any disk-spilled request/response bodies and
    /// spilled SSE events hydrated into memory.
    pub fn materialize_record(
        &self,
        record_id: &str,
        include_base64: bool,
    ) -> Result<CaptureRecord, CoreError> {
        let mut rec = self
            .records
            .get(record_id)
            .cloned()
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        let dir = Some(self.storage.bodies_dir());
        if let Some(req) = rec.request.as_mut()
            && req.has_stored_body()
        {
            hydrate_message_from_disk(dir, req, include_base64)?;
        }
        if let Some(resp) = rec.response.as_mut()
            && resp.has_stored_body()
        {
            hydrate_message_from_disk(dir, resp, include_base64)?;
        }
        if let Some(rel) = rec.events_file.clone().filter(|s| !s.is_empty()) {
            let extra = load_spilled_events(self.storage.bodies_dir(), &rel)?;
            rec.events.extend(extra);
        }
        Ok(rec)
    }

    /// Load a page of SSE events after `after_sequence` (up to `limit`), seamlessly reading
    /// from the capture's spilled events file when `after_sequence` reaches beyond in-memory
    /// events. Returns `(events, has_more)`.
    pub fn load_events_page(
        &self,
        record_id: &str,
        after_sequence: u64,
        limit: usize,
    ) -> Result<(Vec<SseEvent>, bool), CoreError> {
        let rec = self
            .records
            .get(record_id)
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        let mut out: Vec<SseEvent> = rec
            .events
            .iter()
            .filter(|e| e.sequence > after_sequence)
            .take(limit)
            .cloned()
            .collect();
        let in_mem_more = rec
            .events
            .iter()
            .filter(|e| e.sequence > after_sequence)
            .nth(limit)
            .is_some();
        if in_mem_more {
            return Ok((out, true));
        }
        let Some(rel) = rec.events_file.as_deref().filter(|s| !s.is_empty()) else {
            return Ok((out, false));
        };
        let remaining = limit.saturating_sub(out.len());
        let cursor = out.last().map_or(after_sequence, |e| e.sequence);
        if remaining == 0 {
            let (probe, _) = load_spilled_events_page(self.storage.bodies_dir(), rel, cursor, 1)?;
            return Ok((out, !probe.is_empty()));
        }
        let (extra, spilled_more) =
            load_spilled_events_page(self.storage.bodies_dir(), rel, cursor, remaining)?;
        out.extend(extra);
        Ok((out, spilled_more))
    }

    /// Load one SSE event by sequence number from memory or the capture's spilled events file.
    pub fn load_event(
        &self,
        record_id: &str,
        sequence: u64,
    ) -> Result<Option<SseEvent>, CoreError> {
        let rec = self
            .records
            .get(record_id)
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        if let Some(ev) = rec.events.iter().find(|e| e.sequence == sequence) {
            return Ok(Some(ev.clone()));
        }
        if let Some(rel) = rec.events_file.as_deref().filter(|s| !s.is_empty()) {
            return load_spilled_event_by_seq(self.storage.bodies_dir(), rel, sequence);
        }
        Ok(None)
    }

    /// Load all SSE events for a capture (in-memory plus any spilled NDJSON events).
    pub fn load_all_events(&self, record_id: &str) -> Result<Vec<SseEvent>, CoreError> {
        let rec = self
            .records
            .get(record_id)
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))?;
        let mut events = rec.events.clone();
        if let Some(rel) = rec.events_file.as_deref().filter(|s| !s.is_empty()) {
            events.extend(load_spilled_events(self.storage.bodies_dir(), rel)?);
        }
        Ok(events)
    }

    /// Drain LAN proxy connection IDs queued for closure during background pruning (such as
    /// [`Self::state_json`]).
    #[must_use]
    pub fn take_closed_lan_connections(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_closed_lan_connections)
    }

    /// The one state-level LAN expiry path: drop expired 24h device approvals and stale pending
    /// requests, queue every connection of an expired device for closing (drain with
    /// [`Self::take_closed_lan_connections`] and close them), and persist the pruned settings.
    /// Returns the pending requests, the prune result and the persistence result; the queue is
    /// filled even when persisting fails, so expiry always closes connections like manual
    /// removal does.
    pub fn prune_lan_devices(
        &mut self,
        now: f64,
    ) -> (
        Vec<LanPendingRequest>,
        lan_guard::LanPruneResult,
        Result<(), CoreError>,
    ) {
        let (lan_requests, prune) = self.lan_guard.summary(&mut self.settings, now);
        for conn_id in &prune.closed_connection_ids {
            if !self.pending_closed_lan_connections.contains(conn_id) {
                self.pending_closed_lan_connections.push(conn_id.clone());
            }
        }
        let persisted = if prune.expired_ips.is_empty() {
            Ok(())
        } else {
            // Persist without advancing row revisions unless settings consumers observe it.
            let cfg = self.persisted_snapshot();
            self.storage.persist_config(&cfg)
        };
        (lan_requests, prune, persisted)
    }

    fn persisted_snapshot(&self) -> PersistedConfig {
        PersistedConfig {
            settings: self.settings.clone(),
            rules: self.rules.clone(),
            rules_revision: self.rules_revision,
            folders: self.folders.clone(),
            traffic_tools: self.traffic_tools.clone(),
            traffic_tools_revision: self.traffic_tools_revision,
            scenarios: self.scenarios.clone(),
            codecs: self.codecs.clone(),
            productivity: self.productivity.clone(),
        }
    }

    fn persist_with(
        &mut self,
        next_rules: Option<Vec<Rule>>,
        next_folders: Option<Vec<RuleFolder>>,
        next_codecs: Option<Vec<CodecProfile>>,
        next_traffic_tools: Option<TrafficRulesConfig>,
    ) -> Result<(), CoreError> {
        let rules_changed = next_rules.as_ref().is_some_and(|r| r != &self.rules);
        let folders_changed = next_folders.as_ref().is_some_and(|f| f != &self.folders);
        let tools_changed = next_traffic_tools
            .as_ref()
            .is_some_and(|t| t != &self.traffic_tools);

        let rules_revision = self.rules_revision + u64::from(rules_changed);
        let traffic_tools_revision = self.traffic_tools_revision + u64::from(tools_changed);

        let mut cfg = self.persisted_snapshot();
        if let Some(r) = &next_rules {
            cfg.rules = r.clone();
        }
        if let Some(f) = &next_folders {
            cfg.folders = f.clone();
        }
        if let Some(c) = &next_codecs {
            cfg.codecs = c.clone();
        }
        if let Some(t) = &next_traffic_tools {
            cfg.traffic_tools = t.clone();
        }
        cfg.rules_revision = rules_revision;
        cfg.traffic_tools_revision = traffic_tools_revision;

        self.storage.persist_config(&cfg)?;

        if let Some(r) = next_rules {
            self.rules = r;
        }
        if let Some(f) = next_folders {
            self.folders = f;
        }
        if let Some(c) = next_codecs {
            self.codecs = c;
        }
        if let Some(t) = next_traffic_tools {
            self.traffic_tools = t;
        }
        self.rules_revision = rules_revision;
        if folders_changed {
            self.folders_revision += 1;
        }
        self.traffic_tools_revision = traffic_tools_revision;
        self.changed(None);
        Ok(())
    }

    /// Persist current config without incrementing rules/traffic revisions unless changed.
    pub fn persist_config(&mut self) -> Result<(), CoreError> {
        self.persist_with(None, None, None, None)
    }

    /// Lock-free handle to the pause switch and the rule, tool and scenario snapshots.
    ///
    /// The handle stays valid for the life of this state and is kept current by
    /// [`Self::changed`] (with `None`) and [`Self::update_settings`]. Code that assigns
    /// `rules`, `traffic_tools`, `scenarios` or `settings` directly must call
    /// `changed(None)` afterwards so readers of the handle see the edit.
    #[must_use]
    pub fn published(&self) -> Arc<PublishedConfig> {
        Arc::clone(&self.published)
    }

    /// Republish `settings.proxy_enabled` after assigning it directly (without `changed`).
    pub fn publish_proxy_enabled(&self) {
        self.published
            .publish_proxy_enabled(self.settings.proxy_enabled);
    }

    /// Mark a single record dirty in the incremental desktop snapshot cache.
    fn mark_snapshot_row_dirty(&mut self, record_id: &str) {
        if self.snapshot_rows_cache.is_some() {
            self.snapshot_rows_removed.remove(record_id);
            self.snapshot_rows_dirty.insert(record_id.to_string());
        }
    }

    /// Mark settings dirty for snapshot caching after an in-place settings mutation
    /// (such as LAN device expiry pruning).
    pub fn mark_settings_changed(&mut self) {
        self.settings_revision += 1;
        self.config_revision += 1;
    }

    /// Mark state dirty and advance `revision` (`service.py:570-577`).
    pub fn changed(&mut self, record_id: Option<&str>) {
        match record_id {
            None => {
                self.state_rows_dirty = None;
                self.config_revision += 1;
                self.published
                    .publish_pause(self.settings.capture_paused, self.capture_epoch);
                self.published
                    .publish_proxy_enabled(self.settings.proxy_enabled);
                self.published
                    .publish_config(&self.rules, &self.traffic_tools, &self.scenarios);
            }
            Some(id) => {
                if self.records.contains_key(id) {
                    if let Some(dirty) = &mut self.state_rows_dirty {
                        dirty.insert(id.to_string());
                    }
                    self.mark_snapshot_row_dirty(id);
                }
                self.content_revision += 1;
            }
        }
        self.dirty = true;
        self.revision += 1;
        self.published.publish_revision(self.revision);
    }

    // -----------------------------------------------------------------------
    // TLS allowlist pattern matching & retention index
    // -----------------------------------------------------------------------

    /// Build regex pattern strings matching `domains` (with optional `:port`).
    #[must_use]
    pub fn tls_patterns_for(domains: &[String]) -> Vec<String> {
        if domains.is_empty() {
            return vec!["(?!)".to_string()];
        }
        domains
            .iter()
            .map(|domain| {
                let escaped = regex::escape(domain).replace(r"\*", ".*");
                format!("(?i)^{escaped}(?::\\d+)?$")
            })
            .collect()
    }

    /// Build regex pattern strings for the current `settings.tls_domains`.
    #[must_use]
    pub fn tls_patterns(&self) -> Vec<String> {
        Self::tls_patterns_for(&self.settings.tls_domains)
    }

    fn compile_tls_patterns(domains: &[String]) -> Vec<Regex> {
        Self::tls_patterns_for(domains)
            .into_iter()
            .filter_map(|p| Regex::new(&p).ok())
            .collect()
    }

    /// True if `record` is already marked SSL-inspected or matches `patterns`.
    #[must_use]
    pub fn is_tls_allowlisted(record: &CaptureRecord, patterns: &[Regex]) -> bool {
        if record.ssl_inspected == Some(true) {
            return true;
        }
        let target = extract_url_netloc(&record.url).or_else(|| {
            record.host.as_ref().map(|h| match record.port {
                Some(p) => format!("{h}:{p}"),
                None => h.clone(),
            })
        });
        let Some(host) = target else {
            return false;
        };
        if host.is_empty() {
            return false;
        }
        patterns.iter().any(|re| re.is_match(&host))
    }

    fn ensure_retention_index(&mut self) -> &mut RetentionIndex {
        let needs_rebuild = self
            .retention
            .as_ref()
            .is_none_or(|r| r.key != self.settings.tls_domains);
        if needs_rebuild {
            let patterns = Self::compile_tls_patterns(&self.settings.tls_domains);
            let mut limited = RetentionGroup::new();
            let mut inspected = RetentionGroup::new();
            for (id, rec) in &self.records {
                let group = if Self::is_tls_allowlisted(rec, &patterns) {
                    &mut inspected
                } else {
                    &mut limited
                };
                let order = if rec.is_kept() {
                    None
                } else {
                    Some((StartedKey(rec.started_at), id.clone()))
                };
                group.ids.insert(id.clone(), order.clone());
                group.size += self.record_sizes.get(id).copied().unwrap_or(0);
                if let Some(ord) = order {
                    group.evictable.insert(ord);
                }
            }
            self.retention = Some(RetentionIndex {
                key: self.settings.tls_domains.clone(),
                patterns,
                limited,
                inspected,
            });
        }
        self.retention.get_or_insert_with(|| RetentionIndex {
            key: Vec::new(),
            patterns: Vec::new(),
            limited: RetentionGroup::new(),
            inspected: RetentionGroup::new(),
        })
    }

    fn remove_from_retention(&mut self, record_id: &str) {
        let Some(ret) = &mut self.retention else {
            return;
        };
        let size = self.record_sizes.get(record_id).copied().unwrap_or(0);
        for group in [&mut ret.limited, &mut ret.inspected] {
            if let Some(order_opt) = group.ids.remove(record_id) {
                group.size = group.size.saturating_sub(size);
                if let Some(ord) = order_opt {
                    group.evictable.remove(&ord);
                }
                return;
            }
        }
    }

    /// Drop `ids` from `record_order`, keeping the order of the rest.
    fn remove_from_record_order(&mut self, ids: &[String]) {
        for id in ids {
            self.record_order.remove(id);
        }
    }

    fn forget_record_in_memory(&mut self, record_id: &str) {
        self.remove_from_retention(record_id);
        self.json_event_cache.remove(record_id);
        let removed_seq = self.records.remove(record_id).and_then(|rec| rec.seq);
        self.record_order.remove(record_id);
        self.record_sizes.remove(record_id);
        self.event_rows.remove(record_id);
        self.field_row_cache.remove(record_id);
        self.field_engine.remove_record(record_id);
        self.analysis_cache.remove(record_id);
        self.record_revs.remove(record_id);
        self.assertion_summaries.remove(record_id);
        if let Some(dirty) = &mut self.state_rows_dirty {
            dirty.remove(record_id);
        }
        if let Some(cache) = &self.snapshot_rows_cache {
            self.snapshot_rows_dirty.remove(record_id);
            // A record the cache never held (added and evicted within one window) has nothing
            // to remove from it.
            if cache.rows.contains_key(record_id) {
                self.snapshot_rows_removed.insert(record_id.to_string());
            }
        }
        self.refresh_next_seq_after_removal(removed_seq.into_iter());
    }

    /// Next request number for a new capture: one past the highest retained number.
    fn take_next_record_seq(&mut self) -> u64 {
        let seq = self.next_record_seq.max(1);
        self.next_record_seq = seq + 1;
        seq
    }

    /// After records leave memory, continue numbering from the latest retained request so
    /// deleting the newest captures does not leave a gap before the next one.
    fn refresh_next_seq_after_removal(&mut self, mut removed: impl Iterator<Item = u64>) {
        let top = self.next_record_seq.saturating_sub(1);
        if top == 0 || !removed.any(|seq| seq >= top) {
            return;
        }
        self.next_record_seq = self
            .records
            .values()
            .filter_map(|rec| rec.seq)
            .max()
            .unwrap_or(0)
            + 1;
    }

    /// Renumber retained captures sequentially from 1 (oldest first) and reset `next_record_seq`
    /// to one past the last retained capture.
    fn renumber_retained_seqs(&mut self) {
        let mut order: Vec<(f64, u64, String)> = self
            .records
            .values()
            .map(|rec| (rec.started_at, rec.seq.unwrap_or(u64::MAX), rec.id.clone()))
            .collect();
        order.sort_by(|a, b| {
            a.0.total_cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });

        let mut next = 1u64;
        for (_, _, id) in order {
            if let Some(rec) = self.records.get_mut(&id) {
                let desired = Some(next);
                if rec.seq != desired {
                    rec.seq = desired;
                    *self.record_revs.entry(id.clone()).or_insert(0) += 1;
                    if let Some(dirty) = &mut self.state_rows_dirty {
                        dirty.insert(id.clone());
                    }
                    if self.snapshot_rows_cache.is_some() {
                        self.snapshot_rows_dirty.insert(id);
                    }
                }
                next += 1;
            }
        }
        self.next_record_seq = next;
    }

    fn forget_records_in_memory(&mut self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        if ids.len() == 1 {
            self.forget_record_in_memory(&ids[0]);
            return;
        }
        let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
        if let Some(ret) = &mut self.retention {
            for id in &id_set {
                let size = self.record_sizes.get(*id).copied().unwrap_or(0);
                for group in [&mut ret.limited, &mut ret.inspected] {
                    if let Some(order) = group.ids.remove(*id) {
                        group.size = group.size.saturating_sub(size);
                        if let Some(order) = order {
                            group.evictable.remove(&order);
                        }
                        break;
                    }
                }
            }
        }
        self.remove_from_record_order(ids);
        let mut removed_seqs = Vec::new();
        for id in ids {
            self.json_event_cache.remove(id);
            if let Some(seq) = self.records.remove(id).and_then(|rec| rec.seq) {
                removed_seqs.push(seq);
            }
            self.record_sizes.remove(id);
            self.event_rows.remove(id);
            self.field_row_cache.remove(id);
            self.field_engine.remove_record(id);
            self.analysis_cache.remove(id);
            self.record_revs.remove(id);
            self.assertion_summaries.remove(id);
            if let Some(dirty) = &mut self.state_rows_dirty {
                dirty.remove(id);
            }
            if let Some(cache) = &self.snapshot_rows_cache {
                self.snapshot_rows_dirty.remove(id);
                if cache.rows.contains_key(id) {
                    self.snapshot_rows_removed.insert(id.clone());
                }
            }
        }
        self.refresh_next_seq_after_removal(removed_seqs.into_iter());
    }

    // -----------------------------------------------------------------------
    // Save / Evict / Pin / Delete / Discard
    // -----------------------------------------------------------------------

    /// Save or update a capture record, enforcing size, pin budget, retention eviction,
    /// and persistence (`service.py:322-379`).
    ///
    /// Memory is updated before returning; the SQLite write is queued for the background
    /// writer (see [`Storage::flush`]). Equivalent to [`Self::prepare_record`] followed by
    /// [`Self::save_prepared`].
    pub fn save_record(&mut self, record: CaptureRecord) -> Result<(), CoreError> {
        self.try_save_record(record).map_err(|(err, _)| err)
    }

    /// [`Self::save_record`] that hands the record back when nothing was saved, so callers that
    /// moved data out of the stored record (for example SSE event appends) can restore or retry
    /// without cloning it first.
    pub fn try_save_record(
        &mut self,
        record: CaptureRecord,
    ) -> Result<(), (CoreError, Box<CaptureRecord>)> {
        let persisted_events = self
            .event_rows
            .get(&record.id)
            .map_or(0, |(count, _)| *count);
        let prepared = Self::prepare_record_inner(record, persisted_events)?;
        self.save_prepared(prepared)
    }

    /// Normalize `record` and serialize its storage payload and SSE events without touching
    /// engine state, so the work can happen before the engine lock is taken. Save the result
    /// with [`Self::save_prepared`].
    ///
    /// All events are serialized; use [`Self::prepare_record_from`] when the record already has
    /// stored events.
    pub fn prepare_record(record: CaptureRecord) -> Result<PreparedRecord, CoreError> {
        Self::prepare_record_from(record, 0)
    }

    /// [`Self::prepare_record`] that only serializes `record.events[persisted_events..]`, for a
    /// record whose first `persisted_events` events are already stored (an SSE event append).
    /// A wrong hint is harmless: [`Self::save_prepared`] serializes any events it is missing
    /// under the lock and drops any it did not need.
    pub fn prepare_record_from(
        record: CaptureRecord,
        persisted_events: usize,
    ) -> Result<PreparedRecord, CoreError> {
        Self::prepare_record_inner(record, persisted_events).map_err(|(err, _)| err)
    }

    fn prepare_record_inner(
        mut record: CaptureRecord,
        persisted_events: usize,
    ) -> Result<PreparedRecord, (CoreError, Box<CaptureRecord>)> {
        if let Some(req) = &record.request
            && (req.size.is_some() || req.encoded_size.is_some())
        {
            record.request_size = req.size;
            record.request_size_encoded = req.encoded_size;
        }
        if let Some(resp) = &record.response
            && (resp.size.is_some() || resp.encoded_size.is_some())
        {
            record.response_size = resp.size;
            record.response_size_encoded = resp.encoded_size;
        }
        if ENDED_STATES.contains(&record.state.as_str()) && record.ended_at.is_none() {
            let ended = storage::now_epoch_secs();
            record.ended_at = Some(ended);
            record.duration_ms = Some(((ended - record.started_at) * 1000.0).max(0.0));
        }
        SseStatus::finish_diagnostics(&mut record);

        let events_from = if record.events.len() < persisted_events {
            0
        } else {
            persisted_events
        };
        let serialized = (|| -> Result<(PreparedPayload, Vec<String>), CoreError> {
            let mut events = Vec::with_capacity(record.events.len() - events_from);
            for ev in &record.events[events_from..] {
                events.push(serde_json::to_string(ev)?);
            }
            let text = message_text_bytes(record.request.as_ref())
                + message_text_bytes(record.response.as_ref());
            let payload = if text >= COUNTED_PAYLOAD_MIN_TEXT {
                let len = record.storage_payload_len()?;
                // The writer only needs to know whether `events` is empty (it is written as `[]`).
                let held = std::mem::take(&mut record.events);
                let mut snapshot = record.clone();
                record.events = held;
                if !record.events.is_empty() {
                    snapshot.events = vec![SseEvent::default()];
                }
                PreparedPayload::Counted {
                    len,
                    snapshot: Box::new(snapshot),
                }
            } else {
                PreparedPayload::Eager(record.storage_payload_json()?)
            };
            Ok((payload, events))
        })();
        match serialized {
            Ok((payload, events)) => Ok(PreparedRecord {
                record,
                payload,
                events_from,
                events,
            }),
            Err(err) => Err((err, Box::new(record))),
        }
    }

    /// Save a record serialized by [`Self::prepare_record`]; semantics match
    /// [`Self::try_save_record`]. Hands the record back when nothing was saved.
    pub fn save_prepared(
        &mut self,
        prepared: PreparedRecord,
    ) -> Result<(), (CoreError, Box<CaptureRecord>)> {
        let PreparedRecord {
            mut record,
            mut payload,
            events_from,
            mut events,
        } = prepared;
        let record_id = record.id.clone();
        let mut payload_seq: Option<u64> = None;
        // A response can finish using a record snapshot taken before socket attribution
        // resolved. Keep the stored identity for the same trusted local capture.
        let mut payload_stale = false;
        if let Some(previous) = self.records.get(&record_id)
            && previous.device == record.device
            && previous.client_is_local == Some(true)
            && record.client_is_local != Some(false)
        {
            payload_stale |= record.client_is_local != Some(true);
            record.client_is_local = Some(true);
            if record.application.is_none() {
                payload_stale |= previous.application.is_some();
                record.application.clone_from(&previous.application);
            }
            if record.device_id.is_none() && previous.device_id.is_some() {
                payload_stale = true;
                record.device_id.clone_from(&previous.device_id);
                record.device_name.clone_from(&previous.device_name);
                record.device_kind.clone_from(&previous.device_kind);
            }
        }
        // Writers may save their own copy of a capture without its request number (or with an
        // outdated number from before a renumber); keep the engine's stored number, or give a new
        // capture the next one.
        match self.records.get(&record_id).and_then(|prev| prev.seq) {
            Some(prev_seq) if record.seq != Some(prev_seq) => {
                let was_none = record.seq.is_none();
                record.seq = Some(prev_seq);
                if was_none && !payload_stale {
                    // Spliced in front of the payload by the writer instead of moving the payload.
                    payload_seq = Some(prev_seq);
                } else {
                    payload_stale = true;
                }
            }
            Some(_) => {}
            None if record.seq.is_none() => {
                let seq = self.take_next_record_seq();
                record.seq = Some(seq);
                if !payload_stale {
                    // Spliced in front of the payload by the writer instead of moving the payload.
                    payload_seq = Some(seq);
                }
            }
            None => {}
        }
        let (persisted_count, prev_event_bytes) =
            self.event_rows.get(&record_id).copied().unwrap_or((0, 0));

        // The prepared events cover `events_from..`; make them cover what is not stored yet.
        let rewrite = record.events.len() < persisted_count;
        let start_idx = if rewrite { 0 } else { persisted_count };
        let reconciled = (|| -> Result<(), CoreError> {
            if payload_stale {
                payload = PreparedPayload::Eager(record.storage_payload_json()?);
            }
            if events_from < start_idx {
                events.drain(..start_idx - events_from);
            } else if events_from > start_idx {
                let mut missing = Vec::with_capacity(events_from - start_idx + events.len());
                for ev in &record.events[start_idx..events_from] {
                    missing.push(serde_json::to_string(ev)?);
                }
                missing.append(&mut events);
                events = missing;
            }
            Ok(())
        })();
        if let Err(err) = reconciled {
            return Err((err, Box::new(record)));
        }
        let new_event_bytes = if rewrite { 0 } else { prev_event_bytes }
            + events.iter().map(String::len).sum::<usize>();
        let payload_size = payload.len() + payload_seq.map_or(0, seq_prefix_len) + new_event_bytes;
        if payload_size > MAX_CAPTURE {
            return Err((
                CoreError::Validation("Capture exceeds 32 MiB storage limit".to_string()),
                Box::new(record),
            ));
        }

        // Saved captures share the pinned budget: both are kept outside retention.
        if record.is_kept() {
            let mut pinned_count = 1usize;
            let mut pinned_bytes = payload_size;
            for (id, existing) in &self.records {
                if id != &record_id && existing.is_kept() {
                    pinned_count += 1;
                    pinned_bytes += self.record_sizes.get(id).copied().unwrap_or(0);
                }
            }
            if pinned_count > MAX_RECORDS || pinned_bytes > MAX_PINNED_BYTES {
                return Err((
                    CoreError::Validation(
                        "Pinned capture storage limit reached; unpin or delete captures"
                            .to_string(),
                    ),
                    Box::new(record),
                ));
            }
        }

        let limits = self.retention_limits;
        let inspected_max_bytes = (self.settings.inspected_storage_mib as usize) * 1024 * 1024;
        let prev_size = self.record_sizes.get(&record_id).copied().unwrap_or(0);

        self.ensure_retention_index();
        let (is_inspected, evict_ids) = {
            let Some(ret) = self.retention.as_ref() else {
                return Err((
                    CoreError::Internal("retention index unavailable".to_string()),
                    Box::new(record),
                ));
            };
            let is_inspected = Self::is_tls_allowlisted(&record, &ret.patterns);
            let group = if is_inspected {
                &ret.inspected
            } else {
                &ret.limited
            };

            let new_order = if record.is_kept() {
                None
            } else {
                Some((StartedKey(record.started_at), record_id.clone()))
            };

            let (max_records, max_bytes) = if is_inspected {
                (limits.inspected_records, inspected_max_bytes)
            } else {
                (limits.limited_records, limits.limited_bytes)
            };

            // Count and size after this save don't depend on eviction order, so victims are only
            // planned when this save actually pushes the group over a limit. Updating an
            // existing capture (every SSE event) stays O(1) in retained records.
            let (projected_count, projected_size) = match group.ids.get(&record_id) {
                Some(_) => (
                    group.ids.len(),
                    group
                        .size
                        .saturating_add(payload_size)
                        .saturating_sub(prev_size),
                ),
                None => (group.ids.len() + 1, group.size.saturating_add(payload_size)),
            };
            if projected_count <= max_records && projected_size <= max_bytes {
                (is_inspected, Vec::new())
            } else {
                let mut sim_count = group.ids.len();
                let mut sim_size = group.size;
                // The evictable set as it would look after this save: `skip` leaves it and
                // `insert` joins it. Victims are picked by walking the set, not by cloning it.
                let mut skip: Option<&EvictKey> = None;
                let mut insert: Option<&EvictKey> = None;

                if let Some(existing_order) = group.ids.get(&record_id) {
                    if existing_order != &new_order {
                        skip = existing_order.as_ref();
                        insert = new_order.as_ref();
                    }
                    sim_size = sim_size
                        .saturating_add(payload_size)
                        .saturating_sub(prev_size);
                } else {
                    // Might have belonged to the other group previously
                    sim_count += 1;
                    sim_size = sim_size.saturating_add(payload_size);
                    insert = new_order.as_ref();
                }

                let mut existing = group
                    .evictable
                    .iter()
                    .filter(|key| Some(*key) != skip)
                    .peekable();
                let mut evict_ids = Vec::new();
                while sim_count > max_records || sim_size > max_bytes {
                    let victim = match (existing.peek(), insert) {
                        (Some(&next), Some(new)) if new < next => insert.take(),
                        (Some(_), _) => existing.next(),
                        (None, _) => insert.take(),
                    };
                    let Some((_, victim_id)) = victim else {
                        break;
                    };
                    let victim_size = if victim_id == &record_id {
                        payload_size
                    } else {
                        self.record_sizes.get(victim_id).copied().unwrap_or(0)
                    };
                    sim_count = sim_count.saturating_sub(1);
                    sim_size = sim_size.saturating_sub(victim_size);
                    evict_ids.push(victim_id.clone());
                }
                (is_inspected, evict_ids)
            }
        };

        let (payload, lazy_payload, payload_seq) = match payload {
            PreparedPayload::Eager(json) => (json, None, payload_seq),
            PreparedPayload::Counted { len, mut snapshot } => {
                let len = if let Some(seq) = payload_seq {
                    snapshot.seq = Some(seq);
                    len + seq_prefix_len(seq)
                } else {
                    len
                };
                (
                    String::new(),
                    Some(LazyPayload {
                        record: snapshot,
                        len,
                    }),
                    None,
                )
            }
        };
        // Queue the SQLite write + eviction; the writer commits it in a background batch.
        self.storage.enqueue_record_write(
            RecordWrite {
                id: record_id.clone(),
                started_at: record.started_at,
                payload,
                lazy_payload,
                payload_seq,
                rewrite,
                event_start: start_idx,
                events,
                // Not retained and no stored event rows: nothing of it is in SQLite yet.
                new_record: !self.records.contains_key(&record_id)
                    && !self.event_rows.contains_key(&record_id),
            },
            &evict_ids,
        );
        let written_size = payload_size;
        let written_events = record.events.len();
        let written_event_bytes = new_event_bytes;

        // Apply exact retention + memory updates
        let new_order = if record.is_kept() {
            None
        } else {
            Some((StartedKey(record.started_at), record_id.clone()))
        };
        let same_group_same_order = self.retention.as_ref().is_some_and(|ret| {
            let group = if is_inspected {
                &ret.inspected
            } else {
                &ret.limited
            };
            group.ids.get(&record_id) == Some(&new_order)
        });

        if same_group_same_order {
            let ret = self.ensure_retention_index();
            let group = if is_inspected {
                &mut ret.inspected
            } else {
                &mut ret.limited
            };
            group.size = group
                .size
                .saturating_add(written_size)
                .saturating_sub(prev_size);
        } else {
            self.remove_from_retention(&record_id);
            let ret = self.ensure_retention_index();
            let group = if is_inspected {
                &mut ret.inspected
            } else {
                &mut ret.limited
            };
            group.ids.insert(record_id.clone(), new_order.clone());
            group.size = group.size.saturating_add(written_size);
            if let Some(ord) = new_order {
                group.evictable.insert(ord);
            }
        }

        let is_tunnel = record.kind == "tunnel";
        if !self.records.contains_key(&record_id) {
            self.record_order.push(record_id.clone());
        }
        self.records.insert(record_id.clone(), record);
        self.record_sizes.insert(record_id.clone(), written_size);
        self.event_rows
            .insert(record_id.clone(), (written_events, written_event_bytes));
        self.analysis_cache.remove(&record_id);
        if !self.productivity.fields.is_empty() && !is_tunnel {
            self.field_engine.mark_dirty(&record_id);
        }

        for victim in &evict_ids {
            if let Some(rec) = self.records.get(victim) {
                remove_record_spill_files(self.storage.bodies_dir(), rec);
            } else {
                remove_spill_files_for_id(self.storage.bodies_dir(), victim);
            }
        }
        self.forget_records_in_memory(&evict_ids);

        self.changed(Some(&record_id));
        if self.records.contains_key(&record_id) {
            self.record_revs.insert(record_id, self.revision);
        }
        Ok(())
    }

    /// Evict oldest unpinned captures from `"limited"` or `"inspected"` (`service.py:397-405`).
    pub fn evict_group(&mut self, name: &str) -> Result<bool, CoreError> {
        let limits = self.retention_limits;
        let (max_records, max_bytes) = if name == "inspected" {
            (
                limits.inspected_records,
                (self.settings.inspected_storage_mib as usize) * 1024 * 1024,
            )
        } else {
            (limits.limited_records, limits.limited_bytes)
        };

        let victims = {
            self.ensure_retention_index();
            let Some(ret) = self.retention.as_ref() else {
                return Ok(false);
            };
            let group = if name == "inspected" {
                &ret.inspected
            } else {
                &ret.limited
            };
            if group.ids.len() <= max_records && group.size <= max_bytes {
                return Ok(false);
            }
            let mut count = group.ids.len();
            let mut size = group.size;
            let mut victims = Vec::new();
            for (_, victim_id) in &group.evictable {
                if count <= max_records && size <= max_bytes {
                    break;
                }
                let victim_size = self.record_sizes.get(victim_id).copied().unwrap_or(0);
                count = count.saturating_sub(1);
                size = size.saturating_sub(victim_size);
                victims.push(victim_id.clone());
            }
            victims
        };

        if victims.is_empty() {
            return Ok(false);
        }
        self.storage.enqueue_delete_records(&victims);
        self.forget_records_in_memory(&victims);
        self.changed(None);
        Ok(true)
    }

    /// Pin or unpin a retained capture (`POST /api/records/{id}/pin`, `api.py:102-111`).
    pub fn set_pin(&mut self, id: &str, pinned: bool) -> Result<bool, CoreError> {
        let Some(mut updated) = self.records.get(id).cloned() else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        updated.pinned = Some(pinned);
        self.save_record(updated)?;
        Ok(pinned)
    }

    /// Add a retained capture to, or remove it from, the sidebar's Saved list.
    pub fn set_saved(&mut self, id: &str, saved: bool) -> Result<bool, CoreError> {
        let Some(mut updated) = self.records.get(id).cloned() else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        updated.saved = Some(saved);
        self.save_record(updated)?;
        Ok(saved)
    }

    /// Annotate a retained capture (`PATCH /api/records/{id}/annotation`,
    /// `productivity.py:399-414`).
    pub fn annotate_record(
        &mut self,
        id: &str,
        annotation: CaptureAnnotation,
    ) -> Result<CaptureAnnotation, CoreError> {
        let checked = models::validate_annotation(&annotation)?;
        let Some(mut updated) = self.records.get(id).cloned() else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        updated.annotation = Some(checked.clone());
        self.save_record(updated)?;
        Ok(checked)
    }

    /// Delete captures explicitly (`DELETE /api/records` or `DELETE /api/records/{id}`).
    /// Explicit delete removes pinned records too, and `device` matches `deviceId or device`
    /// (`api.py:483-490`).
    pub fn delete_records(
        &mut self,
        id: Option<&str>,
        device: Option<&str>,
    ) -> Result<usize, CoreError> {
        let ids: Vec<String> = self
            .record_order
            .iter()
            .filter(|rec_id| {
                let Some(rec) = self.records.get(*rec_id) else {
                    return false;
                };
                let id_match = id.is_none_or(|target| rec_id.as_str() == target);
                let device_match = device.is_none_or(|target| rec.effective_device() == target);
                id_match && device_match
            })
            .cloned()
            .collect();

        if !ids.is_empty() {
            for rec_id in &ids {
                if let Some(rec) = self.records.get(rec_id) {
                    remove_record_spill_files(self.storage.bodies_dir(), rec);
                }
            }
            self.storage.delete_records(&ids)?;
            self.forget_records_in_memory(&ids);
            self.renumber_retained_seqs();
        }
        // Captures still waiting for their first save are deleted by the same match.
        self.published.note_removed(id, device);
        self.changed(None);
        Ok(ids.len())
    }

    /// Delete every retained live capture (`service.py:457-474`); config & archives stay intact.
    pub fn discard_captures(&mut self) -> Result<(), CoreError> {
        self.storage.discard_captures()?;
        self.published.note_all_removed();
        self.records.clear();
        self.next_record_seq = 1;
        self.record_order.clear();
        self.record_sizes.clear();
        self.event_rows.clear();
        self.retention = None;
        self.field_row_cache.clear();
        self.field_engine.clear_captures();
        self.analysis_cache.clear();
        self.search_cache.clear();
        self.assertion_summaries.clear();
        self.record_revs.clear();
        self.json_event_cache.clear();
        self.state_rows_cache = None;
        self.state_rows_dirty = None;
        self.snapshot_rows_cache = None;
        self.snapshot_rows_dirty.clear();
        self.snapshot_rows_removed.clear();
        self.snapshot_rows_check_fields = false;
        self.content_revision += 1;
        self.changed(None);
        Ok(())
    }

    /// Clear unpinned live captures on startup while preserving pinned records & named archives.
    pub fn clear_unpinned_captures(&mut self) -> Result<usize, CoreError> {
        let deleted = self.storage.clear_unpinned_captures()?;
        // A capture that has not been saved yet is not pinned.
        self.published.note_all_removed();
        let unpinned: Vec<String> = self
            .record_order
            .iter()
            .filter(|id| !self.records.get(*id).is_some_and(CaptureRecord::is_kept))
            .cloned()
            .collect();
        self.forget_records_in_memory(&unpinned);
        self.renumber_retained_seqs();
        self.record_sizes
            .retain(|id, _| self.records.contains_key(id));
        self.event_rows
            .retain(|id, _| self.records.contains_key(id));
        self.retention = None;
        self.state_rows_cache = None;
        self.state_rows_dirty = None;
        self.search_cache.clear();
        self.content_revision += 1;
        self.changed(None);
        Ok(deleted)
    }

    // -----------------------------------------------------------------------
    // Record Detail & State Snapshots / Deltas / ETag
    // -----------------------------------------------------------------------

    /// Build `GET /api/records/{id}` payload with optional `compact=1` and `afterEvent=N`
    /// (`api.py:64-78`).
    pub fn get_record_detail(
        &self,
        id: &str,
        compact: bool,
        after_event: Option<isize>,
    ) -> Result<Value, CoreError> {
        let Some(rec) = self.records.get(id) else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        let is_sse = rec.is_sse_record();
        let incremental = compact || after_event.is_some();
        let mut val = if incremental {
            rec.to_value_without_events()?
        } else {
            serde_json::to_value(rec)?
        };
        let Some(obj) = val.as_object_mut() else {
            return Err(CoreError::Internal("Expected JSON object".to_string()));
        };
        obj.insert("isSSE".to_string(), Value::Bool(is_sse));
        if is_sse {
            obj.insert(
                "sseStatus".to_string(),
                Value::String(SseStatus::from_record(rec).as_str().to_string()),
            );
        }

        if incremental {
            let events = &rec.events;
            let start = match after_event {
                Some(n) if n >= 0 && (n as usize) <= events.len() => n as usize,
                _ => 0,
            };
            let selected: Vec<SseEvent> = events[start..]
                .iter()
                .map(|ev| if compact { ev.to_compact() } else { ev.clone() })
                .collect();
            obj.insert("events".to_string(), serde_json::to_value(selected)?);
            obj.insert("eventsFrom".to_string(), Value::Number(start.into()));
        }
        Ok(val)
    }

    fn has_json_events(&mut self, record_id: &str) -> bool {
        let Some(events) = self.records.get(record_id).map(|r| &r.events) else {
            return false;
        };
        let (mut count, mut found) = self
            .json_event_cache
            .get(record_id)
            .copied()
            .unwrap_or((0, false));
        if events.len() < count {
            count = 0;
            found = false;
        }
        if !found {
            found = events[count..].iter().any(models::is_json_event_data);
        }
        self.json_event_cache
            .insert(record_id.to_string(), (events.len(), found));
        found
    }

    fn build_state_rows_for(
        &mut self,
        ids: &[String],
    ) -> (Vec<StateRow>, BTreeMap<String, String>) {
        let mut rows = Vec::with_capacity(ids.len());
        let mut icons = BTreeMap::new();
        for id in ids {
            let has_json = {
                let is_sse = self
                    .records
                    .get(id)
                    .is_some_and(CaptureRecord::is_sse_record);
                if is_sse {
                    self.has_json_events(id)
                } else {
                    false
                }
            };
            let Some(r) = self.records.get(id) else {
                continue;
            };
            let is_sse = r.is_sse_record();
            let sse_status = if is_sse {
                Some(SseStatus::from_record(r))
            } else {
                None
            };
            let app_row = r.application.as_ref().map(|app| {
                if let (Some(app_id), Some(icon)) = (&app.id, &app.icon)
                    && !icon.is_empty()
                {
                    icons.entry(app_id.clone()).or_insert_with(|| icon.clone());
                }
                app.without_icon()
            });
            let fields = self
                .field_row_cache
                .get(id)
                .filter(|v| !v.is_empty())
                .cloned();
            rows.push(StateRow {
                id: r.id.clone(),
                seq: r.seq,
                url: r.url.clone(),
                method: r.method.clone(),
                status_code: r.status_code,
                device: r.device.clone(),
                started_at: r.started_at,
                ended_at: r.ended_at,
                duration_ms: r.duration_ms,
                state: r.state.clone(),
                event_count: r.event_count,
                error: r.error.clone(),
                interruption_reason: r.interruption_reason.clone(),
                kind: r.kind.clone(),
                is_encrypted: r.is_encrypted,
                ssl_inspected: r.ssl_inspected,
                host: r.host.clone(),
                port: r.port,
                application: app_row,
                client_is_local: r.client_is_local,
                pinned: r.is_pinned(),
                saved: r.is_saved(),
                annotation: r.annotation.clone(),
                tls_failure: r.tls_failure.clone(),
                device_id: r.device_id.clone(),
                device_name: r.device_name.clone(),
                is_sse,
                server_ms: r.timings.as_ref().and_then(|t| t.server_ms),
                device_platform: r.device_platform().map(str::to_string),
                sse_status,
                assertion_summary: self.assertion_summaries.get(id).cloned(),
                rev: self.record_revs.get(id).copied().unwrap_or(0),
                request_content_type: r.content_type("request"),
                response_content_type: r.content_type("response"),
                has_json_events: has_json,
                fields,
            });
        }
        (rows, icons)
    }

    /// Pending breakpoint gate snapshots ordered by arrival.
    #[must_use]
    pub fn pending_summary(&self) -> Vec<PendingGate> {
        self.pending_order
            .iter()
            .filter_map(|t| self.pending.get(t))
            .map(|entry| entry.gate.clone())
            .collect()
    }

    /// Build `(ordered_rows, app_icons)` for desktop UI snapshots, caching `Arc<StateRow>` per
    /// record and updating order and icons incrementally so unchanged rows keep their `Arc`.
    pub fn snapshot_rows_and_icons(
        &mut self,
    ) -> (Arc<Vec<Arc<StateRow>>>, Arc<HashMap<String, String>>) {
        if let Some(cache) = &mut self.snapshot_rows_cache
            && self.snapshot_rows_dirty.is_empty()
            && self.snapshot_rows_removed.is_empty()
            && !self.snapshot_rows_check_fields
        {
            cache.revision = self.revision;
            return (
                Arc::clone(&cache.ordered_rows),
                Arc::clone(&cache.app_icons),
            );
        }

        let Some(mut cache) = self.snapshot_rows_cache.take() else {
            self.snapshot_rows_dirty.clear();
            self.snapshot_rows_removed.clear();
            self.snapshot_rows_check_fields = false;

            let mut order_set: BTreeSet<(StartedKey, String)> = BTreeSet::new();
            for (id, rec) in &self.records {
                order_set.insert((StartedKey(rec.started_at), id.clone()));
            }
            let order: Vec<String> = order_set.iter().rev().map(|(_, id)| id.clone()).collect();
            let (built_rows, _) = self.build_state_rows_for(&order);

            let mut rows = HashMap::with_capacity(built_rows.len());
            let mut order_map: BTreeMap<(StartedKey, String), OrderSlot> = BTreeMap::new();
            let mut ordered_rows = Vec::with_capacity(built_rows.len());
            let mut app_icon_sources: HashMap<String, BTreeSet<(StartedKey, String)>> =
                HashMap::new();
            let mut app_icons = HashMap::new();
            for (pos, row) in built_rows.into_iter().enumerate() {
                let id = row.id.clone();
                let started_key = StartedKey(row.started_at);
                let icon_app_id = self.records.get(&id).and_then(|rec| {
                    let app = rec.application.as_ref()?;
                    let app_id = app.id.as_ref()?;
                    let icon = app.icon.as_deref()?;
                    if icon.is_empty() {
                        return None;
                    }
                    app_icon_sources
                        .entry(app_id.clone())
                        .or_default()
                        .insert((started_key, id.clone()));
                    app_icons
                        .entry(app_id.clone())
                        .or_insert_with(|| icon.to_string());
                    Some(app_id.clone())
                });
                let arc_row = Arc::new(row);
                let pos = Arc::new(AtomicUsize::new(pos));
                ordered_rows.push(Arc::clone(&arc_row));
                order_map.insert(
                    (started_key, id.clone()),
                    OrderSlot {
                        row: Arc::clone(&arc_row),
                        pos: Arc::clone(&pos),
                    },
                );
                rows.insert(
                    id,
                    CachedSnapshotRow {
                        row: arc_row,
                        started_key,
                        icon_app_id,
                        pos,
                    },
                );
            }

            let ordered_rows = Arc::new(ordered_rows);
            let app_icons = Arc::new(app_icons);
            self.snapshot_rows_cache = Some(SnapshotRowsCache {
                revision: self.revision,
                rows,
                order_set: order_map,
                ordered_rows: Arc::clone(&ordered_rows),
                app_icon_sources,
                app_icons: Arc::clone(&app_icons),
            });
            return (ordered_rows, app_icons);
        };

        let removed = std::mem::take(&mut self.snapshot_rows_removed);
        let mut dirty = std::mem::take(&mut self.snapshot_rows_dirty);
        let check_fields = std::mem::take(&mut self.snapshot_rows_check_fields);

        if check_fields {
            for (id, cached) in &cache.rows {
                let expected = self
                    .field_row_cache
                    .get(id)
                    .filter(|v| !v.is_empty())
                    .map(Vec::as_slice);
                if cached.row.fields.as_deref() != expected {
                    dirty.insert(id.clone());
                }
            }
        }

        let mut order_changed = false;
        let mut affected_icon_apps: HashSet<String> = HashSet::new();

        for id in removed {
            if self.records.contains_key(&id) {
                dirty.insert(id);
                continue;
            }
            if let Some(old) = cache.rows.remove(&id) {
                order_changed = true;
                cache.order_set.remove(&(old.started_key, id.clone()));
                if let Some(old_app_id) = old.icon_app_id {
                    if let Some(set) = cache.app_icon_sources.get_mut(&old_app_id) {
                        set.remove(&(old.started_key, id));
                    }
                    affected_icon_apps.insert(old_app_id);
                }
            }
        }

        let mut to_build: Vec<String> = Vec::with_capacity(dirty.len());
        for id in dirty {
            if !self.records.contains_key(&id) {
                if let Some(old) = cache.rows.remove(&id) {
                    order_changed = true;
                    cache.order_set.remove(&(old.started_key, id.clone()));
                    if let Some(old_app_id) = old.icon_app_id {
                        if let Some(set) = cache.app_icon_sources.get_mut(&old_app_id) {
                            set.remove(&(old.started_key, id));
                        }
                        affected_icon_apps.insert(old_app_id);
                    }
                }
                continue;
            }
            to_build.push(id);
        }

        let mut in_place_updates: Vec<(usize, Arc<StateRow>)> = Vec::new();
        if !to_build.is_empty() {
            let (built_rows, _) = self.build_state_rows_for(&to_build);
            for row in built_rows {
                let id = row.id.clone();
                let new_started_key = StartedKey(row.started_at);
                let new_icon_app_id = self.records.get(&id).and_then(|rec| {
                    let app = rec.application.as_ref()?;
                    let app_id = app.id.as_ref()?;
                    let icon = app.icon.as_deref()?;
                    (!icon.is_empty()).then(|| app_id.clone())
                });

                if let Some(old) = cache.rows.get_mut(&id) {
                    if old.started_key != new_started_key {
                        order_changed = true;
                        let slot = cache.order_set.remove(&(old.started_key, id.clone()));
                        cache.order_set.insert(
                            (new_started_key, id.clone()),
                            slot.unwrap_or_else(|| OrderSlot {
                                row: Arc::clone(&old.row),
                                pos: Arc::clone(&old.pos),
                            }),
                        );
                    }
                    if old.icon_app_id != new_icon_app_id || old.started_key != new_started_key {
                        if let Some(old_app_id) = &old.icon_app_id {
                            if let Some(set) = cache.app_icon_sources.get_mut(old_app_id) {
                                set.remove(&(old.started_key, id.clone()));
                            }
                            affected_icon_apps.insert(old_app_id.clone());
                        }
                        if let Some(new_app_id) = &new_icon_app_id {
                            cache
                                .app_icon_sources
                                .entry(new_app_id.clone())
                                .or_default()
                                .insert((new_started_key, id.clone()));
                            affected_icon_apps.insert(new_app_id.clone());
                        }
                    } else if let Some(app_id) = &new_icon_app_id {
                        affected_icon_apps.insert(app_id.clone());
                    }

                    old.started_key = new_started_key;
                    old.icon_app_id = new_icon_app_id;
                    if old.row.as_ref() != &row {
                        let arc_row = Arc::new(row);
                        old.row = Arc::clone(&arc_row);
                        if let Some(slot) = cache.order_set.get_mut(&(new_started_key, id.clone()))
                        {
                            slot.row = Arc::clone(&arc_row);
                        }
                        if !order_changed {
                            in_place_updates.push((old.pos.load(AtomicOrdering::Relaxed), arc_row));
                        }
                    }
                } else {
                    order_changed = true;
                    if let Some(new_app_id) = &new_icon_app_id {
                        cache
                            .app_icon_sources
                            .entry(new_app_id.clone())
                            .or_default()
                            .insert((new_started_key, id.clone()));
                        affected_icon_apps.insert(new_app_id.clone());
                    }
                    let arc_row = Arc::new(row);
                    let pos = Arc::new(AtomicUsize::new(0));
                    cache.order_set.insert(
                        (new_started_key, id.clone()),
                        OrderSlot {
                            row: Arc::clone(&arc_row),
                            pos: Arc::clone(&pos),
                        },
                    );
                    cache.rows.insert(
                        id,
                        CachedSnapshotRow {
                            row: arc_row,
                            started_key: new_started_key,
                            icon_app_id: new_icon_app_id,
                            pos,
                        },
                    );
                }
            }
        }

        if order_changed {
            let mut new_ordered = Vec::with_capacity(cache.order_set.len());
            for (ix, (_, slot)) in cache.order_set.iter().rev().enumerate() {
                slot.pos.store(ix, AtomicOrdering::Relaxed);
                new_ordered.push(Arc::clone(&slot.row));
            }
            cache.ordered_rows = Arc::new(new_ordered);
        } else if !in_place_updates.is_empty() {
            let ordered = Arc::make_mut(&mut cache.ordered_rows);
            for (pos, row) in in_place_updates {
                if let Some(slot) = ordered.get_mut(pos) {
                    *slot = row;
                }
            }
        }

        for app_id in affected_icon_apps {
            let top_id = cache
                .app_icon_sources
                .get(&app_id)
                .and_then(|set| set.last())
                .map(|(_, id)| id.as_str());
            match top_id {
                None => {
                    cache.app_icon_sources.remove(&app_id);
                    if cache.app_icons.contains_key(&app_id) {
                        Arc::make_mut(&mut cache.app_icons).remove(&app_id);
                    }
                }
                Some(top_id) => {
                    let top_icon = self
                        .records
                        .get(top_id)
                        .and_then(|r| r.application.as_ref())
                        .and_then(|a| a.icon.as_deref())
                        .filter(|s| !s.is_empty());
                    match top_icon {
                        Some(icon) => {
                            if cache.app_icons.get(&app_id).map(String::as_str) != Some(icon) {
                                Arc::make_mut(&mut cache.app_icons)
                                    .insert(app_id, icon.to_string());
                            }
                        }
                        None => {
                            if cache.app_icons.contains_key(&app_id) {
                                Arc::make_mut(&mut cache.app_icons).remove(&app_id);
                            }
                        }
                    }
                }
            }
        }

        cache.revision = self.revision;
        let ordered_rows = Arc::clone(&cache.ordered_rows);
        let app_icons = Arc::clone(&cache.app_icons);
        self.snapshot_rows_cache = Some(cache);
        (ordered_rows, app_icons)
    }

    /// Build or reuse cached `Arc` slices for heavy configuration fields in desktop snapshots.
    pub fn snapshot_config(&mut self) -> SnapshotConfig {
        if let Some(cache) = &self.snapshot_config_cache
            && cache.config_revision == self.config_revision
        {
            return cache.parts.clone();
        }

        let next = if let Some(mut cache) = self.snapshot_config_cache.take() {
            if cache.settings_revision != self.settings_revision
                || cache.parts.settings.settings != self.settings
                || cache.parts.settings.proxy_running != self.proxy_running
                || cache.parts.settings.proxy_error != self.proxy_error
            {
                cache.parts.settings = Arc::new(SettingsSnapshot {
                    settings: self.settings.clone(),
                    proxy_running: self.proxy_running,
                    proxy_error: self.proxy_error.clone(),
                });
                cache.settings_revision = self.settings_revision;
            }
            if cache.rules_revision != self.rules_revision
                || cache.parts.rules.as_slice() != self.rules.as_slice()
            {
                cache.parts.rules = Arc::new(self.rules.clone());
                cache.rules_revision = self.rules_revision;
            }
            if cache.folders_revision != self.folders_revision
                || cache.parts.folders.as_slice() != self.folders.as_slice()
            {
                cache.parts.folders = Arc::new(self.folders.clone());
                cache.folders_revision = self.folders_revision;
            }
            if cache.traffic_tools_revision != self.traffic_tools_revision {
                cache.parts.traffic_tools = Arc::new(self.traffic_tools.summary());
                cache.traffic_tools_revision = self.traffic_tools_revision;
            }
            if cache.scenarios_revision != self.scenarios_revision
                || cache.parts.scenarios.as_slice() != self.scenarios.as_slice()
            {
                cache.parts.scenarios = Arc::new(self.scenarios.clone());
                cache.scenarios_revision = self.scenarios_revision;
            }
            if cache.productivity_revision != self.productivity_revision
                || cache.parts.saved_filters.as_slice() != self.productivity.views.as_slice()
            {
                cache.parts.saved_filters = Arc::new(self.productivity.views.clone());
                cache.productivity_revision = self.productivity_revision;
            }
            cache.config_revision = self.config_revision;
            cache
        } else {
            SnapshotConfigCache {
                config_revision: self.config_revision,
                settings_revision: self.settings_revision,
                rules_revision: self.rules_revision,
                folders_revision: self.folders_revision,
                traffic_tools_revision: self.traffic_tools_revision,
                scenarios_revision: self.scenarios_revision,
                productivity_revision: self.productivity_revision,
                parts: SnapshotConfig {
                    settings: Arc::new(SettingsSnapshot {
                        settings: self.settings.clone(),
                        proxy_running: self.proxy_running,
                        proxy_error: self.proxy_error.clone(),
                    }),
                    rules: Arc::new(self.rules.clone()),
                    folders: Arc::new(self.folders.clone()),
                    traffic_tools: Arc::new(self.traffic_tools.summary()),
                    scenarios: Arc::new(self.scenarios.clone()),
                    saved_filters: Arc::new(self.productivity.views.clone()),
                },
            }
        };

        let parts = next.parts.clone();
        self.snapshot_config_cache = Some(next);
        parts
    }

    /// Produce `(etag, json_body)` for `GET /api/state?since=...` (`service.py:526-568`).
    /// Reuses cached per-row JSON strings and only re-serializes dirty/new rows.
    pub fn state_json(&mut self, since: Option<&str>) -> Result<(String, String), CoreError> {
        let cache_stale = self
            .state_rows_cache
            .as_ref()
            .is_none_or(|c| c.revision != self.revision);

        if cache_stale {
            let previous_cache = self.state_rows_cache.take();
            let (mut previous_rows, previous_icons) = match previous_cache {
                Some(c) => (c.rows, Some(c.icons)),
                None => (HashMap::new(), None),
            };

            let mut ordered: Vec<(&String, f64)> = self
                .records
                .iter()
                .map(|(id, rec)| (id, rec.started_at))
                .collect();
            ordered.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(a.0)));
            let order: Vec<String> = ordered.into_iter().map(|(id, _)| id.clone()).collect();

            let selected: Vec<String> = order
                .iter()
                .filter(|id| {
                    self.state_rows_dirty.is_none()
                        || self
                            .state_rows_dirty
                            .as_ref()
                            .is_some_and(|dirty| dirty.contains(*id))
                        || !previous_rows.contains_key(*id)
                })
                .cloned()
                .collect();

            let (changed_rows, _) = self.build_state_rows_for(&selected);
            let mut rows = HashMap::with_capacity(order.len());
            for row in changed_rows {
                let text = serde_json::to_string(&row)?;
                let changed_at = match previous_rows.get(&row.id) {
                    Some((prev_text, prev_rev)) if prev_text == &text => *prev_rev,
                    _ => self.revision,
                };
                rows.insert(row.id, (text, changed_at));
            }

            let mut icons = BTreeMap::new();
            for id in &order {
                if !rows.contains_key(id)
                    && let Some(prev) = previous_rows.remove(id)
                {
                    rows.insert(id.clone(), prev);
                }
                if let Some(app) = self.records.get(id).and_then(|r| r.application.as_ref())
                    && let (Some(app_id), Some(icon)) = (&app.id, &app.icon)
                    && !icon.is_empty()
                {
                    icons.entry(app_id.clone()).or_insert_with(|| icon.clone());
                }
            }

            let icons_json = serde_json::to_string(&icons)?;
            let icons_rev = match previous_icons {
                Some((prev_json, prev_rev)) if prev_json == icons_json => prev_rev,
                _ => self.revision,
            };

            self.state_rows_cache = Some(StateRowsCache {
                revision: self.revision,
                order,
                rows,
                icons: (icons_json, icons_rev),
            });
            self.state_rows_dirty = Some(HashSet::new());
        }

        let now = storage::now_epoch_secs();
        let (lan_requests, _prune, persisted) = self.prune_lan_devices(now);
        persisted?;

        let summary_payload = StateSummaryPayload {
            settings: SummarySettings {
                settings: &self.settings,
                proxy_running: self.proxy_running,
                proxy_error: &self.proxy_error,
            },
            lan_requests,
            lan_device_ttl_seconds: DEVICE_TTL_SECONDS as u64,
            rules: &self.rules,
            rules_revision: self.rules_revision,
            folders: &self.folders,
            traffic_tools: self.traffic_tools.summary(),
            traffic_tools_revision: self.traffic_tools_revision,
            pending: self.pending_summary(),
            productivity: ProductivitySummary {
                revision: self.productivity_revision,
                fields: self.productivity.fields.len(),
                assertions: self
                    .productivity
                    .assertions
                    .iter()
                    .filter(|a| a.enabled)
                    .count(),
                replay_running: self.replay_running,
            },
        };
        let summary_json = serde_json::to_string(&summary_payload)?;

        let mut crc = Crc::new();
        crc.update(summary_json.as_bytes());
        let etag = format!("{}-{}-{:08x}", self.instance, self.revision, crc.sum());
        let head = format!(
            "{},\"etag\":\"{}\",\"instance\":\"{}\",\"revision\":{}",
            &summary_json[..summary_json.len() - 1],
            etag,
            self.instance,
            self.revision
        );

        let base = since.and_then(|s| {
            let prefix = format!("{}:", self.instance);
            s.strip_prefix(&prefix)?.parse::<u64>().ok()
        });

        let Some(cache) = self.state_rows_cache.as_ref() else {
            return Err(CoreError::Internal("State rows cache missing".to_string()));
        };
        let body = match base {
            Some(b) if b <= self.revision => {
                let mut changed_parts = Vec::new();
                for id in &cache.order {
                    if let Some((text, at)) = cache.rows.get(id)
                        && *at > b
                    {
                        changed_parts.push(text.as_str());
                    }
                }
                let changed_str = changed_parts.join(",");
                let ids_json = serde_json::to_string(&cache.order)?;
                if cache.icons.1 > b {
                    format!(
                        "{head},\"delta\":true,\"rows\":[{changed_str}],\"ids\":{ids_json},\
                         \"applicationIcons\":{}}}",
                        cache.icons.0
                    )
                } else {
                    format!("{head},\"delta\":true,\"rows\":[{changed_str}],\"ids\":{ids_json}}}")
                }
            }
            _ => {
                let records_parts: Vec<&str> = cache
                    .order
                    .iter()
                    .filter_map(|id| cache.rows.get(id).map(|(t, _)| t.as_str()))
                    .collect();
                let records_json = format!("[{}]", records_parts.join(","));
                format!(
                    "{head},\"records\":{records_json},\"applicationIcons\":{}}}",
                    cache.icons.0
                )
            }
        };

        Ok((etag, body))
    }

    // -----------------------------------------------------------------------
    // Settings, Rules, Folders, Traffic Tools, Workspaces
    // -----------------------------------------------------------------------

    /// Apply `PUT /api/settings` with `mcpTlsBaseline` CAS and validation (`api.py:116-186`).
    pub fn update_settings(
        &mut self,
        mut update: SettingsUpdate,
        has_active_flows: bool,
    ) -> Result<SettingsUpdateOutcome, CoreError> {
        if let Some(baseline) = update.mcp_tls_baseline.take() {
            let baseline_set: HashSet<String> = baseline.into_iter().collect();
            let current_set: HashSet<String> = self.settings.tls_domains.iter().cloned().collect();
            if baseline_set != current_set {
                return Err(CoreError::RevisionConflict(RevisionConflict {
                    code: "revision_conflict".to_string(),
                    message: "TLS patterns changed. Read settings again before editing."
                        .to_string(),
                    conflict_key: Some("mcpTlsBaseline".to_string()),
                    current_revision: None,
                }));
            }
        }

        if let Some(running) = update.running.take() {
            update.proxy_enabled = Some(running);
        }

        let validated_lan_devices = match &update.lan_devices {
            Some(list) => Some(lan_guard::validate_devices(list)?),
            None => None,
        };
        let validated_destinations = match &update.lan_allowed_destinations {
            Some(list) => Some(lan_guard::validate_destinations(list)?),
            None => None,
        };
        if let Some(mib) = update.inspected_storage_mib {
            let (low, high) = INSPECTED_MIB_RANGE;
            if mib < low || mib > high {
                return Err(CoreError::Validation(format!(
                    "inspectedStorageMiB must be an integer from {low} to {high}"
                )));
            }
        }
        if let Some(port) = update.proxy_port
            && (port < 1024 || port == self.management_port)
        {
            return Err(CoreError::Validation(
                "Proxy port must be 1024..65535 and different from management port".to_string(),
            ));
        }
        if let Some(host) = &update.listen_host
            && host != "127.0.0.1"
            && host != "0.0.0.0"
        {
            return Err(CoreError::Validation(
                "listenHost must be 127.0.0.1 or 0.0.0.0".to_string(),
            ));
        }
        if let Some(domains) = &update.tls_domains {
            models::validate_tls_domains(domains)?;
        }

        let next_port = update.proxy_port.unwrap_or(self.settings.proxy_port);
        let next_host = update
            .listen_host
            .as_deref()
            .unwrap_or(&self.settings.listen_host);
        let next_enabled = update.proxy_enabled.unwrap_or(self.settings.proxy_enabled);
        let listener_changed =
            next_port != self.settings.proxy_port || next_host != self.settings.listen_host;
        if listener_changed && next_enabled && has_active_flows {
            return Err(CoreError::Validation(
                "Wait for active flows to finish before changing proxy listener".to_string(),
            ));
        }

        let previous = self.settings.clone();
        let mut next = previous.clone();

        if let Some(expiry) = update.lan_device_expiry {
            if expiry && !previous.lan_device_expiry {
                next.lan_device_approvals.clear();
            }
            next.lan_device_expiry = expiry;
        }
        if let Some(v) = update.capture_paused {
            next.capture_paused = v;
        }
        if let Some(v) = update.proxy_enabled {
            next.proxy_enabled = v;
        }
        if let Some(v) = update.proxy_port {
            next.proxy_port = v;
        }
        if let Some(v) = update.listen_host {
            next.listen_host = v;
        }
        if let Some(v) = update.tls_domains {
            next.tls_domains = v;
        }
        if let Some(v) = validated_lan_devices {
            next.lan_devices = v;
        }
        if let Some(v) = validated_destinations {
            next.lan_allowed_destinations = v;
        }
        if let Some(v) = update.inspected_storage_mib {
            next.inspected_storage_mib = v;
        }
        if let Some(v) = update.export_include_metadata {
            next.export_include_metadata = v;
        }

        let mut cfg = self.persisted_snapshot();
        cfg.settings = next.clone();
        self.storage.persist_config(&cfg)?;

        let capture_paused_changed = next.capture_paused != previous.capture_paused;
        let proxy_enabled_changed = next.proxy_enabled != previous.proxy_enabled;
        let tls_domains_changed = next.tls_domains != previous.tls_domains;

        if next.capture_paused && !previous.capture_paused {
            self.capture_epoch += 1;
            self.release_all_gates_on_pause();
        }

        self.settings = next.clone();
        self.settings_revision += 1;
        // Pause and resume take effect for lock-free readers at this point, not at `changed`.
        self.published
            .publish_pause(self.settings.capture_paused, self.capture_epoch);
        self.published
            .publish_proxy_enabled(self.settings.proxy_enabled);
        let evict_res = if next.inspected_storage_mib < previous.inspected_storage_mib {
            self.evict_group("inspected").map(|_| ())
        } else {
            Ok(())
        };

        let removed_lan_devices: Vec<String> = previous
            .lan_devices
            .iter()
            .filter(|d| !next.lan_devices.contains(*d))
            .cloned()
            .collect();
        let mut closed_connection_ids = self
            .lan_guard
            .connections_to_close_for_removed(&previous.lan_devices, &next.lan_devices);
        // Removing an allowed destination revokes access that open LAN connections and tunnels
        // may already rely on. Connections are tracked per client, not per destination, so
        // close every LAN connection; clients reconnect through the current destination checks.
        let destination_removed = previous
            .lan_allowed_destinations
            .iter()
            .any(|d| !next.lan_allowed_destinations.contains(d));
        if destination_removed {
            for id in self.lan_guard.lan_connection_ids() {
                if !closed_connection_ids.contains(&id) {
                    closed_connection_ids.push(id);
                }
            }
        }

        self.changed(None);
        evict_res?;

        Ok(SettingsUpdateOutcome {
            settings: next,
            listener_changed,
            proxy_enabled_changed,
            tls_domains_changed,
            capture_paused_changed,
            removed_lan_devices,
            closed_connection_ids,
        })
    }

    /// Replace rules with optimistic revision concurrency (`PUT /api/rules`, `api.py:221-233`).
    pub fn put_rules(
        &mut self,
        revision: Option<u64>,
        rules: Vec<Rule>,
    ) -> Result<(Vec<Rule>, u64), CoreError> {
        let Some(rev) = revision else {
            return Err(CoreError::RevisionRequired(
                "Read rulesRevision from /api/state and include it when saving rules.".to_string(),
            ));
        };
        if rev != self.rules_revision {
            return Err(CoreError::RevisionConflict(RevisionConflict {
                code: "revision_conflict".to_string(),
                message:
                    "Rules changed in another window or MCP client. Reload rules before saving."
                        .to_string(),
                conflict_key: Some("rulesRevision".to_string()),
                current_revision: Some(self.rules_revision),
            }));
        }
        models::validate_rules(&rules, &self.folders)?;
        let ordered = models::ordered_rules(&rules, &self.folders);
        self.persist_with(Some(ordered), None, None, None)?;
        Ok((self.rules.clone(), self.rules_revision))
    }

    /// Import shared `.sgrules` v1 bundles (`POST /api/rules/import`, `api.py:235-268`).
    ///
    /// Appends disabled top-level copies with fresh IDs into the current rule list and advances
    /// `rulesRevision` so concurrent revision-checked editors never lose changes.
    pub fn import_rule_bundles(
        &mut self,
        bundles: &[Value],
    ) -> Result<RuleImportSummary, CoreError> {
        if bundles.is_empty() || bundles.len() > MAX_RULE_BUNDLE_FILES {
            return Err(CoreError::Validation(
                "Choose one or more Streamglass rule files".to_string(),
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
        let mut order = (self.rules.len() + 1) as f64;
        for folder in &self.folders {
            if folder.parent_id.is_none()
                && let Some(o) = folder.order
                && o.is_finite()
            {
                order = order.max(o);
            }
        }
        for rule in &self.rules {
            if rule.folder_id.is_none()
                && let Some(o) = rule.order
                && o.is_finite()
            {
                order = order.max(o);
            }
        }

        let mut imported = Vec::new();
        for bundle in bundles {
            let Some(obj) = bundle.as_object() else {
                return Err(CoreError::Validation(
                    "Expected a Streamglass rule file (version 1)".to_string(),
                ));
            };
            let valid_envelope = obj.len() == 3
                && obj.get("format").and_then(Value::as_str) == Some(RULE_BUNDLE_FORMAT)
                && obj.get("version").and_then(Value::as_i64) == Some(RULE_BUNDLE_VERSION);
            let Some(rules_arr) = obj.get("rules").and_then(Value::as_array) else {
                return Err(CoreError::Validation(
                    "Expected a Streamglass rule file (version 1)".to_string(),
                ));
            };
            if !valid_envelope || rules_arr.is_empty() {
                return Err(CoreError::Validation(
                    "Expected a Streamglass rule file (version 1)".to_string(),
                ));
            }
            if self.rules.len() + imported.len() + rules_arr.len() > MAX_RULES {
                return Err(CoreError::Validation(
                    "Import would exceed the profile limit of 500 rules".to_string(),
                ));
            }
            for entry in rules_arr {
                let Some(rule_obj) = entry.as_object() else {
                    return Err(CoreError::Validation("Invalid shared rule".to_string()));
                };
                if rule_obj
                    .keys()
                    .any(|key| !PORTABLE_KEYS.contains(&key.as_str()))
                {
                    return Err(CoreError::Validation("Invalid shared rule".to_string()));
                }
                let mut extra = Map::new();
                if let Some(name_val) = rule_obj.get("name") {
                    let Some(name_str) = name_val.as_str() else {
                        return Err(CoreError::Validation("Invalid shared rule".to_string()));
                    };
                    extra.insert("name".to_string(), Value::String(name_str.to_string()));
                }
                let pattern = match rule_obj.get("pattern") {
                    None => String::new(),
                    Some(v) => v
                        .as_str()
                        .ok_or_else(|| CoreError::Validation("Invalid shared rule".to_string()))?
                        .to_string(),
                };
                let method = match rule_obj.get("method") {
                    None => "*".to_string(),
                    Some(v) => v
                        .as_str()
                        .ok_or_else(|| CoreError::Validation("Invalid shared rule".to_string()))?
                        .to_string(),
                };
                let stages = match rule_obj.get("stages") {
                    None => Vec::new(),
                    Some(v) => {
                        let arr = v.as_array().ok_or_else(|| {
                            CoreError::Validation("Invalid shared rule".to_string())
                        })?;
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let s = item.as_str().ok_or_else(|| {
                                CoreError::Validation("Invalid shared rule".to_string())
                            })?;
                            out.push(s.to_string());
                        }
                        out
                    }
                };
                let breakpoint = match rule_obj.get("breakpoint") {
                    None => true,
                    Some(v) => v
                        .as_bool()
                        .ok_or_else(|| CoreError::Validation("Invalid shared rule".to_string()))?,
                };
                let script = match rule_obj.get("script") {
                    None => None,
                    Some(v) => Some(
                        v.as_str()
                            .ok_or_else(|| {
                                CoreError::Validation("Invalid shared rule".to_string())
                            })?
                            .to_string(),
                    ),
                };
                imported.push(Rule {
                    id: Uuid::new_v4().to_string(),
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

        let mut combined = self.rules.clone();
        combined.extend(imported.iter().cloned());
        models::validate_rules(&combined, &self.folders)?;
        let ordered = models::ordered_rules(&combined, &self.folders);
        self.persist_with(Some(ordered), None, None, None)?;
        let scripts = imported
            .iter()
            .filter(|r| r.breakpoint == Some(false))
            .count();
        Ok(RuleImportSummary {
            breakpoints: imported.len() - scripts,
            scripts,
        })
    }

    /// Create a rule folder (`POST /api/folders`, `api.py:298-353`).
    pub fn create_folder(&mut self, input: FolderMutation) -> Result<RuleFolder, CoreError> {
        let Some(raw_name) = input.name else {
            return Err(CoreError::Validation(
                "Expected folder name and kind".to_string(),
            ));
        };
        let Some(kind) = input.kind else {
            return Err(CoreError::Validation(
                "Expected folder name and kind".to_string(),
            ));
        };
        let trimmed = raw_name.trim().to_string();
        if trimmed.is_empty() || trimmed.chars().count() > 128 {
            return Err(CoreError::Validation(
                "Folder name must contain 1..128 characters".to_string(),
            ));
        }
        if !matches!(kind.as_str(), "breakpoints" | "scripts") {
            return Err(CoreError::Validation(
                "Folder kind must be breakpoints or scripts".to_string(),
            ));
        }
        if let Some(order) = input.order
            && !models::valid_order(order)
        {
            return Err(CoreError::Validation(
                "Folder order must be a finite number".to_string(),
            ));
        }
        let parent_id = input.parent_id.flatten();
        let new_folder = RuleFolder {
            id: Uuid::new_v4().to_string(),
            name: trimmed,
            kind,
            parent_id,
            enabled: input.enabled,
            expanded: input.expanded,
            order: input.order,
        };
        let mut folders = self.folders.clone();
        folders.push(new_folder.clone());
        let folders = models::validate_folders(folders)?;
        let ordered = models::ordered_rules(&self.rules, &folders);
        self.persist_with(Some(ordered), Some(folders), None, None)?;
        Ok(new_folder)
    }

    /// Update a rule folder (`PATCH /api/folders/{id}`, `api.py:298-353`).
    /// Toggling `enabled` cascades to all descendant folders and contained rules.
    pub fn update_folder(
        &mut self,
        folder_id: &str,
        input: FolderMutation,
    ) -> Result<RuleFolder, CoreError> {
        if input.kind.is_some()
            || (input.name.is_none()
                && input.parent_id.is_none()
                && input.enabled.is_none()
                && input.expanded.is_none()
                && input.order.is_none())
        {
            return Err(CoreError::Validation("Expected folder name".to_string()));
        }
        let Some(existing) = self.folders.iter().find(|f| f.id == folder_id).cloned() else {
            return Err(CoreError::NotFound("Folder not found".to_string()));
        };
        let mut updated = existing;
        if let Some(name) = input.name {
            let trimmed = name.trim().to_string();
            if trimmed.is_empty() || trimmed.chars().count() > 128 {
                return Err(CoreError::Validation(
                    "Folder name must contain 1..128 characters".to_string(),
                ));
            }
            updated.name = trimmed;
        }
        if let Some(parent_opt) = input.parent_id {
            updated.parent_id = parent_opt;
        }
        if let Some(enabled) = input.enabled {
            updated.enabled = Some(enabled);
        }
        if let Some(expanded) = input.expanded {
            updated.expanded = Some(expanded);
        }
        if let Some(order) = input.order {
            if !models::valid_order(order) {
                return Err(CoreError::Validation(
                    "Folder order must be a finite number".to_string(),
                ));
            }
            updated.order = Some(order);
        }

        let mut folders: Vec<RuleFolder> = self
            .folders
            .iter()
            .map(|f| {
                if f.id == folder_id {
                    updated.clone()
                } else {
                    f.clone()
                }
            })
            .collect();
        let mut rules = self.rules.clone();

        if let Some(enabled) = input.enabled {
            let below = models::folder_descendants(&folders, folder_id);
            for f in &mut folders {
                if below.contains(&f.id) {
                    f.enabled = Some(enabled);
                }
            }
            for r in &mut rules {
                if let Some(fid) = &r.folder_id
                    && (fid == folder_id || below.contains(fid))
                {
                    r.enabled = Some(enabled);
                }
            }
        }

        let folders = models::validate_folders(folders)?;
        let ordered = models::ordered_rules(&rules, &folders);
        self.persist_with(Some(ordered), Some(folders), None, None)?;
        Ok(updated)
    }

    /// Delete a folder, lifting child folders and rules up one level (`api.py:306-317`).
    pub fn delete_folder(&mut self, folder_id: &str) -> Result<(), CoreError> {
        let Some(existing) = self.folders.iter().find(|f| f.id == folder_id).cloned() else {
            return Err(CoreError::NotFound("Folder not found".to_string()));
        };
        let parent = existing.parent_id;
        let folders: Vec<RuleFolder> = self
            .folders
            .iter()
            .filter(|f| f.id != folder_id)
            .map(|f| {
                let mut f = f.clone();
                if f.parent_id.as_deref() == Some(folder_id) {
                    f.parent_id = parent.clone();
                }
                f
            })
            .collect();
        let rules: Vec<Rule> = self
            .rules
            .iter()
            .map(|r| {
                let mut r = r.clone();
                if r.folder_id.as_deref() == Some(folder_id) {
                    r.folder_id = parent.clone();
                }
                r
            })
            .collect();
        let ordered = models::ordered_rules(&rules, &folders);
        self.persist_with(Some(ordered), Some(folders), None, None)
    }

    /// Replace traffic tools with optimistic revision concurrency
    /// (`PUT /api/traffic-tools`, `api.py:88-100`).
    pub fn put_traffic_tools(
        &mut self,
        revision: Option<u64>,
        config: TrafficRulesConfig,
    ) -> Result<(TrafficRulesConfig, u64), CoreError> {
        let Some(rev) = revision else {
            return Err(CoreError::RevisionRequired(
                "Read /api/traffic-tools and include its revision when saving traffic tools."
                    .to_string(),
            ));
        };
        if rev != self.traffic_tools_revision {
            return Err(CoreError::RevisionConflict(RevisionConflict {
                code: "revision_conflict".to_string(),
                message:
                    "Traffic tools changed in another window or MCP client. Reload before saving."
                        .to_string(),
                conflict_key: Some("trafficToolsRevision".to_string()),
                current_revision: Some(self.traffic_tools_revision),
            }));
        }
        config.validate()?;
        self.persist_with(None, None, None, Some(config))?;
        Ok((self.traffic_tools.clone(), self.traffic_tools_revision))
    }

    /// Export current workspace snapshot (`GET /api/workspace-config`, `api.py:236-239`).
    #[must_use]
    pub fn workspace_snapshot(&self) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            tls_domains: self.settings.tls_domains.clone(),
            rules: self.rules.clone(),
            folders: self.folders.clone(),
            traffic_tools: self.traffic_tools.clone(),
            scenarios: ScenariosSection {
                rules: self.scenarios.clone(),
            },
            codecs: self.codecs.clone(),
            productivity: self.productivity.clone(),
        }
    }

    /// Validate and atomically apply a workspace snapshot with full memory rollback on persistence
    /// failure (`api.py:242-288`).
    pub fn apply_workspace(
        &mut self,
        mut snapshot: WorkspaceSnapshot,
    ) -> Result<WorkspaceSnapshot, CoreError> {
        snapshot.validate()?;
        let ordered = models::ordered_rules(&snapshot.rules, &snapshot.folders);

        let prev_snapshot = self.workspace_snapshot();
        let prev_used = self.scenario_used.clone();
        let prev_prod_rev = self.productivity_revision;
        let prev_settings_rev = self.settings_revision;
        let prev_folders_rev = self.folders_revision;
        let prev_scenarios_rev = self.scenarios_revision;

        self.settings.tls_domains = snapshot.tls_domains.clone();
        self.settings_revision += 1;
        self.folders = snapshot.folders.clone();
        self.folders_revision += 1;
        self.scenarios = snapshot.scenarios.rules.clone();
        self.scenarios_revision += 1;
        self.scenario_used.clear();
        self.codecs = snapshot.codecs.clone();
        self.productivity = snapshot.productivity.clone();
        self.productivity_revision += 1;
        self.analysis_cache.clear();
        self.invalidate_fields();

        if let Err(err) = self.persist_with(
            Some(ordered),
            None,
            None,
            Some(snapshot.traffic_tools.clone()),
        ) {
            self.settings.tls_domains = prev_snapshot.tls_domains;
            self.settings_revision = prev_settings_rev;
            self.rules = prev_snapshot.rules;
            self.folders = prev_snapshot.folders;
            self.folders_revision = prev_folders_rev;
            self.traffic_tools = prev_snapshot.traffic_tools;
            self.scenarios = prev_snapshot.scenarios.rules;
            self.scenarios_revision = prev_scenarios_rev;
            self.scenario_used = prev_used;
            self.codecs = prev_snapshot.codecs;
            self.productivity = prev_snapshot.productivity;
            self.productivity_revision = prev_prod_rev;
            self.invalidate_fields();
            return Err(err);
        }

        self.codec_keys
            .retain(|id, _| self.codecs.iter().any(|p| &p.id == id));
        Ok(self.workspace_snapshot())
    }

    /// Update scenarios (`PUT /api/scenarios`, `lab.py:143-148`).
    pub fn put_scenarios(&mut self, rules: Vec<ScenarioConfig>) -> Result<(), CoreError> {
        let validated = models::validate_scenarios(&rules)?;
        let prev = std::mem::replace(&mut self.scenarios, validated);
        let prev_used = std::mem::take(&mut self.scenario_used);
        if let Err(err) = self.persist_config() {
            self.scenarios = prev;
            self.scenario_used = prev_used;
            return Err(err);
        }
        self.scenarios_revision += 1;
        Ok(())
    }

    /// Update codecs and prune session keys for removed codecs (`codecs.py:168-173`).
    pub fn put_codecs(&mut self, profiles: Vec<CodecProfile>) -> Result<(), CoreError> {
        let validated = models::validate_codecs(&profiles)?;
        self.persist_with(None, None, Some(validated.clone()), None)?;
        self.codec_keys
            .retain(|id, _| validated.iter().any(|p| &p.id == id));
        Ok(())
    }

    /// Update productivity preferences with revision check (`productivity.py:365-384`).
    pub fn put_productivity(
        &mut self,
        revision: u64,
        config: ProductivityConfig,
    ) -> Result<(u64, ProductivityConfig), CoreError> {
        if revision != self.productivity_revision {
            return Err(CoreError::Conflict {
                code: "revision_conflict".to_string(),
                message: "Tools changed elsewhere. Reload before saving.".to_string(),
            });
        }
        config.validate()?;
        let prev = std::mem::replace(&mut self.productivity, config);
        if let Err(err) = self.persist_config() {
            self.productivity = prev;
            return Err(err);
        }
        self.analysis_cache.clear();
        self.invalidate_fields();
        self.productivity_revision += 1;
        self.changed(None);
        Ok((self.productivity_revision, self.productivity.clone()))
    }

    // -----------------------------------------------------------------------
    // Phase 1B Integration: Search, Codecs, Custom Fields, Analysis, Fixtures
    // -----------------------------------------------------------------------

    /// Clear field caches and re-queue non-tunnel captures when field config changes.
    pub fn invalidate_fields(&mut self) {
        self.field_row_cache.clear();
        self.state_rows_dirty = None;
        if self.snapshot_rows_cache.is_some() {
            self.snapshot_rows_check_fields = true;
        }
        let has_fields = !self.productivity.fields.is_empty();
        let ids: Vec<String> = self
            .records
            .iter()
            .filter(|(_, r)| r.kind != "tunnel")
            .map(|(id, _)| id.clone())
            .collect();
        self.field_engine.invalidate_all(ids, has_fields);
    }

    /// Evaluate queued non-scripted custom fields newest-first within `budget`
    /// (`custom_fields.py:347-360`).
    pub fn drain_custom_fields(&mut self, budget: Duration) -> bool {
        let changed = self.field_engine.drain(
            &self.records,
            &self.record_revs,
            &self.productivity.fields,
            &mut self.field_row_cache,
            budget,
        );
        if changed && self.snapshot_rows_cache.is_some() {
            self.snapshot_rows_check_fields = true;
        }
        changed
    }

    /// Evaluate the single newest dirty record including `onCustomField` scripts
    /// (`custom_fields.py:372-379`).
    pub fn drain_scripted_custom_field(
        &mut self,
        runner: Option<&dyn CustomFieldScriptRunner>,
    ) -> bool {
        let changed = self.field_engine.drain_one_scripted(
            &self.records,
            &self.record_revs,
            &self.productivity.fields,
            &mut self.field_row_cache,
            runner,
        );
        if changed && self.snapshot_rows_cache.is_some() {
            self.snapshot_rows_check_fields = true;
        }
        changed
    }

    /// Evaluate full-text custom fields for `GET /api/records/{id}/fields` (`api.py:290-296`).
    pub fn evaluate_record_fields(
        &mut self,
        id: &str,
        runner: Option<&dyn CustomFieldScriptRunner>,
        notify: bool,
    ) -> Result<Value, CoreError> {
        let Some(record) = self.records.get(id).cloned() else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        let rev = self.record_revs.get(id).copied().unwrap_or(0);
        let (fields, row_update) =
            self.field_engine
                .evaluate_full(&record, rev, &self.productivity.fields, runner);
        if let Some(vals) = row_update {
            self.field_row_cache.insert(id.to_string(), vals);
            self.mark_snapshot_row_dirty(id);
            if notify {
                self.changed(None);
            }
        }
        Ok(json!({
            "id": id,
            "rev": rev,
            "fields": fields,
        }))
    }

    /// Store or clear a session-only AES key (`POST /api/codecs/{id}/key`, `codecs.py:175-188`).
    pub fn set_codec_key(&mut self, codec_id: &str, key: &str) -> Result<bool, CoreError> {
        if key.chars().count() > 1024 {
            return Err(CoreError::Validation(
                "Expected a session key string under 1024 characters".to_string(),
            ));
        }
        let Some(profile) = self.codecs.iter().find(|p| p.id == codec_id) else {
            return Err(CoreError::Validation("Select an AES codec".to_string()));
        };
        if !profile.kind.starts_with("aes-") {
            return Err(CoreError::Validation("Select an AES codec".to_string()));
        }
        if key.is_empty() {
            self.codec_keys.remove(codec_id);
            Ok(false)
        } else {
            codecs::key_bytes(profile, Some(key))?;
            self.codec_keys
                .insert(codec_id.to_string(), key.to_string());
            Ok(true)
        }
    }

    /// Execute `GET /api/search` using the multi-entry LRU cache (`search.py:79-107`).
    pub fn search(
        &mut self,
        scope: &str,
        query: &str,
        mode: &str,
    ) -> Result<SearchResult, CoreError> {
        let scope = SearchScope::from_api_str(scope)?;
        let mode = SearchMode::parse(mode)?;
        self.search_cache.search(
            &self.record_order,
            &self.records,
            &self.record_revs,
            self.content_revision,
            scope,
            query,
            mode,
        )
    }

    /// Execute single or compound AND/OR search across any [`SearchScope`].
    pub fn search_with_scope(
        &mut self,
        scope: SearchScope,
        query: &str,
        mode: SearchMode,
        extra_conditions: &[SearchCondition],
    ) -> Result<SearchResult, CoreError> {
        self.search_cache.search_compound(
            &self.record_order,
            &self.records,
            &self.record_revs,
            self.content_revision,
            scope,
            query,
            mode,
            extra_conditions,
        )
    }

    /// Compute cached correlation facts, custom fields, and assertions for `record_id`
    /// (`productivity.py:332-339`).
    pub fn analyze_record(
        &mut self,
        id: &str,
        now_secs: Option<f64>,
    ) -> Result<RecordAnalysis, CoreError> {
        let Some(record) = self.records.get(id) else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        let fact = if let Some(cached) = self.analysis_cache.get(id) {
            cached.clone()
        } else {
            let computed = productivity::compute_facts(record, &self.productivity);
            self.analysis_cache.insert(id.to_string(), computed.clone());
            computed
        };
        let rev = self.record_revs.get(id).copied().unwrap_or(0);
        let fields_res = self
            .field_engine
            .evaluate(record, rev, &self.productivity.fields, false);
        let fields: Vec<Value> = fields_res
            .into_iter()
            .filter_map(|f| serde_json::to_value(f).ok())
            .collect();
        let now = now_secs.unwrap_or_else(storage::now_epoch_secs);
        let assertions = productivity::evaluate_assertions(record, &self.productivity, &fact, now);
        Ok(RecordAnalysis {
            id: record.id.clone(),
            correlations: fact.correlations,
            first_inventory_at: fact.first_inventory_at,
            first_data_at: fact.first_data_at,
            warnings: fact.warnings,
            fields,
            assertions,
        })
    }

    /// Recompute `assertion_summaries` across all records when any assertion is enabled
    /// (`productivity.py:342-361`). Returns `true` if summaries changed.
    pub fn refresh_assertion_summaries(&mut self, now_secs: f64) -> bool {
        self.analysis_cache
            .retain(|id, _| self.records.contains_key(id));
        let active = self.productivity.assertions.iter().any(|a| a.enabled);
        let mut next: HashMap<String, AssertionSummaryCounts> = HashMap::new();
        if active {
            for (id, record) in &self.records {
                let fact = self
                    .analysis_cache
                    .entry(id.clone())
                    .or_insert_with(|| productivity::compute_facts(record, &self.productivity));
                let assertions =
                    productivity::evaluate_assertions(record, &self.productivity, fact, now_secs);
                let mut counts = AssertionSummaryCounts::default();
                for check in &assertions {
                    match check.result.as_str() {
                        "pass" => counts.pass += 1,
                        "fail" => counts.fail += 1,
                        "pending" => counts.pending += 1,
                        "unknown" => counts.unknown += 1,
                        _ => {}
                    }
                }
                if counts.pass + counts.fail + counts.pending + counts.unknown > 0 {
                    next.insert(id.clone(), counts);
                }
            }
        }
        if next != self.assertion_summaries {
            if self.snapshot_rows_cache.is_some() {
                for (id, counts) in &next {
                    if self.assertion_summaries.get(id) != Some(counts) {
                        self.snapshot_rows_removed.remove(id);
                        self.snapshot_rows_dirty.insert(id.clone());
                    }
                }
                for id in self.assertion_summaries.keys() {
                    if !next.contains_key(id) {
                        self.snapshot_rows_removed.remove(id);
                        self.snapshot_rows_dirty.insert(id.clone());
                    }
                }
            }
            self.assertion_summaries = next;
            self.changed(None);
            true
        } else {
            false
        }
    }

    /// Create a disabled Map Local fixture from a retained capture record
    /// (`lab.py:70-110, 150-160`).
    pub fn build_fixture_from_record(
        &self,
        id: &str,
        name: Option<&str>,
        timed_sse: bool,
    ) -> Result<MapLocalRule, CoreError> {
        let Some(record) = self.records.get(id) else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        let needs_hydration = record
            .response
            .as_ref()
            .is_some_and(HttpMessage::has_stored_body)
            || record.events_file.as_deref().is_some_and(|s| !s.is_empty());
        if needs_hydration {
            let hydrated = self.materialize_record(id, true)?;
            return scenarios::make_fixture(&hydrated, name, timed_sse);
        }
        scenarios::make_fixture(record, name, timed_sse)
    }

    // -----------------------------------------------------------------------
    // Pending Breakpoint Gates
    // -----------------------------------------------------------------------

    /// Insert a new pending breakpoint gate and mark its capture record `"paused"`.
    pub fn insert_pending_gate(&mut self, gate: PendingGate, original: Value) {
        let token = gate.token.clone();
        let record_id = gate.record_id.clone();
        if let Some(rec) = self.records.get_mut(&record_id) {
            rec.state = "paused".to_string();
            self.mark_snapshot_row_dirty(&record_id);
        }
        self.pending.insert(
            token.clone(),
            LivePendingGate {
                gate,
                original,
                resolved: false,
            },
        );
        self.pending_order.push(token);
        self.changed(None);
    }

    /// Look up an unresolved pending breakpoint gate by token.
    #[must_use]
    pub fn get_pending_gate(&self, token: &str) -> Option<&LivePendingGate> {
        self.pending.get(token).filter(|g| !g.resolved)
    }

    /// Mark a pending breakpoint gate resolved, remove it, and restore capture state.
    pub fn resolve_pending_gate(&mut self, token: &str) -> Result<LivePendingGate, CoreError> {
        let Some(mut removed) = self.pending.remove(token) else {
            return Err(CoreError::Conflict {
                code: "stale_gate".to_string(),
                message: "Breakpoint is no longer pending".to_string(),
            });
        };
        if removed.resolved {
            return Err(CoreError::Conflict {
                code: "stale_gate".to_string(),
                message: "Breakpoint is no longer pending".to_string(),
            });
        }
        removed.resolved = true;
        self.pending_order.retain(|t| t != token);
        if let Some(rec) = self.records.get_mut(&removed.gate.record_id)
            && rec.state == "paused"
        {
            rec.state = if removed.gate.stage == "event" {
                "streaming".to_string()
            } else {
                "pending".to_string()
            };
            self.mark_snapshot_row_dirty(&removed.gate.record_id);
        }
        self.changed(None);
        Ok(removed)
    }

    /// Release all pending gates with their original values when capture is paused
    /// (`service.py:622-624`).
    pub fn release_all_gates_on_pause(&mut self) -> Vec<(String, Value)> {
        let mut released = Vec::new();
        let tokens: Vec<String> = self.pending_order.drain(..).collect();
        for token in tokens {
            if let Some(entry) = self.pending.remove(&token)
                && !entry.resolved
            {
                if let Some(rec) = self.records.get_mut(&entry.gate.record_id)
                    && rec.state == "paused"
                {
                    rec.state = if entry.gate.stage == "event" {
                        "streaming".to_string()
                    } else {
                        "pending".to_string()
                    };
                    self.mark_snapshot_row_dirty(&entry.gate.record_id);
                }
                released.push((token, entry.original));
            }
        }
        if !released.is_empty() {
            self.changed(None);
        }
        released
    }
}

/// Number loaded captures sequentially from 1 (oldest first) on open, returning the next
/// sequence number (`records.len() + 1`).
fn renumber_loaded_seqs(records: &mut [CaptureRecord]) -> u64 {
    let mut indices: Vec<usize> = (0..records.len()).collect();
    indices.sort_by(|&a, &b| {
        records[a]
            .started_at
            .total_cmp(&records[b].started_at)
            .then_with(|| {
                records[a]
                    .seq
                    .unwrap_or(u64::MAX)
                    .cmp(&records[b].seq.unwrap_or(u64::MAX))
            })
            .then_with(|| records[a].id.cmp(&records[b].id))
    });
    let mut next = 1u64;
    for idx in indices {
        records[idx].seq = Some(next);
        next += 1;
    }
    next
}

/// Length of the `"seq":N,` text that [`RecordWrite::stored_payload`] adds after the opening
/// brace of a payload.
fn seq_prefix_len(seq: u64) -> usize {
    storage::seq_prefix(seq).len()
}

/// Extract `netloc` (authority without path/query/fragment) matching Python
/// `urllib.parse.urlsplit(url).netloc`.
fn extract_url_netloc(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        None
    } else {
        Some(authority.to_string())
    }
}
