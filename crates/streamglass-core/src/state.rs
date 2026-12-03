//! Authoritative in-memory `EngineState` behind `parking_lot::RwLock`.
//!
//! Owns retained captures, retention eviction (preserving pinned records; never truncating
//! forwarded data), state/rules/traffic/productivity/content revisions, `etag`/`since` serialized
//! row delta cache, compact detail views, `mcpTlsBaseline` CAS, and atomic workspace save/load.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use flate2::Crc;
use parking_lot::RwLock;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::codecs;
use crate::custom_fields::CustomFieldEngine;
use crate::lan_guard::{self, DEVICE_TTL_SECONDS, LanGuard};
use crate::models::{
    self, ApplicationInfo, CaptureAnnotation, CaptureRecord, CodecProfile, CoreError,
    CustomFieldScriptRunner, ENDED_STATES, INSPECTED_MIB_RANGE, LanPendingRequest, MAX_CAPTURE,
    MAX_INSPECTED_RECORDS, MAX_LIMITED_BYTES, MAX_PINNED_BYTES, MAX_RECORDS, MAX_RULE_BUNDLE_FILES,
    MAX_RULES, MapLocalRule, PendingGate, ProductivityConfig, RULE_BUNDLE_FORMAT,
    RULE_BUNDLE_VERSION, RevisionConflict, Rule, RuleFolder, RuleImportSummary, ScenarioConfig,
    ScenariosSection, SearchCondition, Settings, SettingsUpdate, SseEvent, SseStatus,
    TlsFailureInfo, TrafficRulesConfig, TrafficToolsSummary, WorkspaceSnapshot,
};
use crate::productivity::{self, RecordAnalysis, RecordFacts};
use crate::scenarios;
use crate::search::{SearchCache, SearchMode, SearchResult, SearchScope};
use crate::storage::{self, PersistedConfig, Storage};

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

#[derive(Debug, Clone)]
struct RetentionGroup {
    ids: HashMap<String, Option<(f64, String)>>,
    size: usize,
    evictable: Vec<(f64, String)>,
}

impl RetentionGroup {
    fn new() -> Self {
        Self {
            ids: HashMap::new(),
            size: 0,
            evictable: Vec::new(),
        }
    }

    fn insert_order(&mut self, order: (f64, String)) {
        let pos = self
            .evictable
            .binary_search_by(|probe| {
                probe
                    .0
                    .total_cmp(&order.0)
                    .then_with(|| probe.1.cmp(&order.1))
            })
            .unwrap_or_else(|e| e);
        self.evictable.insert(pos, order);
    }

    fn remove_order(&mut self, order: &(f64, String)) {
        if let Ok(pos) = self.evictable.binary_search_by(|probe| {
            probe
                .0
                .total_cmp(&order.0)
                .then_with(|| probe.1.cmp(&order.1))
        }) {
            self.evictable.remove(pos);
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

#[derive(Debug, Clone)]
struct SnapshotRowsCache {
    revision: u64,
    rows: HashMap<String, StateRow>,
    ordered_rows: Vec<StateRow>,
    app_icons: HashMap<String, String>,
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

/// Authoritative in-memory streamglass engine state and caches.
pub struct EngineState {
    pub storage: Storage,
    pub management_port: u16,
    pub settings: Settings,
    pub lan_guard: LanGuard,
    pub rules: Vec<Rule>,
    pub rules_revision: u64,
    pub folders: Vec<RuleFolder>,
    pub traffic_tools: TrafficRulesConfig,
    pub traffic_tools_revision: u64,
    pub scenarios: Vec<ScenarioConfig>,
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
    pub record_order: Vec<String>,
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
    pending_closed_lan_connections: Vec<String>,
    retention_limits: RetentionLimits,
    retention: Option<RetentionIndex>,
    state_rows_cache: Option<StateRowsCache>,
    state_rows_dirty: Option<HashSet<String>>,
    snapshot_rows_cache: Option<SnapshotRowsCache>,
    snapshot_rows_dirty: Option<HashSet<String>>,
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

        let mut records = HashMap::with_capacity(loaded.records.len());
        let mut record_order = Vec::with_capacity(loaded.records.len());
        for rec in loaded.records {
            record_order.push(rec.id.clone());
            records.insert(rec.id.clone(), rec);
        }

        let instance = Uuid::new_v4().simple().to_string()[..8].to_string();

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
            lan_guard: LanGuard::new(),
            rules: cfg.rules,
            rules_revision: cfg.rules_revision,
            folders: cfg.folders,
            traffic_tools: cfg.traffic_tools,
            traffic_tools_revision: cfg.traffic_tools_revision,
            scenarios: cfg.scenarios,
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
            record_sizes: loaded.record_sizes,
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
            pending_closed_lan_connections: Vec::new(),
            retention_limits: RetentionLimits::default(),
            retention: None,
            state_rows_cache: None,
            state_rows_dirty: None,
            snapshot_rows_cache: None,
            snapshot_rows_dirty: None,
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

    /// Drain LAN proxy connection IDs queued for closure during background pruning (such as
    /// [`Self::state_json`]).
    #[must_use]
    pub fn take_closed_lan_connections(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_closed_lan_connections)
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
        self.traffic_tools_revision = traffic_tools_revision;
        self.changed(None);
        Ok(())
    }

    /// Persist current config without incrementing rules/traffic revisions unless changed.
    pub fn persist_config(&mut self) -> Result<(), CoreError> {
        self.persist_with(None, None, None, None)
    }

    /// Mark state dirty and advance `revision` (`service.py:570-577`).
    pub fn changed(&mut self, record_id: Option<&str>) {
        match record_id {
            None => {
                self.state_rows_dirty = None;
                self.snapshot_rows_dirty = None;
            }
            Some(id) => {
                if self.records.contains_key(id) {
                    if let Some(dirty) = &mut self.state_rows_dirty {
                        dirty.insert(id.to_string());
                    }
                    if let Some(dirty) = &mut self.snapshot_rows_dirty {
                        dirty.insert(id.to_string());
                    }
                }
                self.content_revision += 1;
            }
        }
        self.dirty = true;
        self.revision += 1;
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
                let order = if rec.is_pinned() {
                    None
                } else {
                    Some((rec.started_at, id.clone()))
                };
                group.ids.insert(id.clone(), order.clone());
                group.size += self.record_sizes.get(id).copied().unwrap_or(0);
                if let Some(ord) = order {
                    group.evictable.push(ord);
                }
            }
            limited
                .evictable
                .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            inspected
                .evictable
                .sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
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
                    group.remove_order(&ord);
                }
                return;
            }
        }
    }

    fn forget_record_in_memory(&mut self, record_id: &str) {
        self.remove_from_retention(record_id);
        self.json_event_cache.remove(record_id);
        self.records.remove(record_id);
        self.record_order.retain(|id| id != record_id);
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
        if let Some(dirty) = &mut self.snapshot_rows_dirty {
            dirty.remove(record_id);
        }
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
                    if group.ids.remove(*id).is_some() {
                        group.size = group.size.saturating_sub(size);
                        break;
                    }
                }
            }
            ret.limited
                .evictable
                .retain(|(_, id)| !id_set.contains(id.as_str()));
            ret.inspected
                .evictable
                .retain(|(_, id)| !id_set.contains(id.as_str()));
        }
        self.record_order.retain(|id| !id_set.contains(id.as_str()));
        for id in ids {
            self.json_event_cache.remove(id);
            self.records.remove(id);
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
            if let Some(dirty) = &mut self.snapshot_rows_dirty {
                dirty.remove(id);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Save / Evict / Pin / Delete / Discard
    // -----------------------------------------------------------------------

    /// Save or update a capture record, enforcing size, pin budget, retention eviction,
    /// and atomic SQLite persistence (`service.py:322-379`).
    /// If persistence fails, in-memory state is left unmodified.
    pub fn save_record(&mut self, record: CaptureRecord) -> Result<(), CoreError> {
        self.try_save_record(record).map_err(|(err, _)| err)
    }

    /// [`Self::save_record`] that hands the record back when nothing was saved, so callers that
    /// moved data out of the stored record (for example SSE event appends) can restore or retry
    /// without cloning it first.
    pub fn try_save_record(
        &mut self,
        mut record: CaptureRecord,
    ) -> Result<(), (CoreError, Box<CaptureRecord>)> {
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

        let record_id = record.id.clone();
        // A response can finish using a record snapshot taken before socket attribution
        // resolved. Keep the stored identity for the same trusted local capture.
        if let Some(previous) = self.records.get(&record_id)
            && previous.device == record.device
            && previous.client_is_local == Some(true)
            && record.client_is_local != Some(false)
        {
            record.client_is_local = Some(true);
            if record.application.is_none() {
                record.application.clone_from(&previous.application);
            }
            if record.device_id.is_none() && previous.device_id.is_some() {
                record.device_id.clone_from(&previous.device_id);
                record.device_name.clone_from(&previous.device_name);
                record.device_kind.clone_from(&previous.device_kind);
            }
        }
        let (persisted_count, prev_event_bytes) =
            self.event_rows.get(&record_id).copied().unwrap_or((0, 0));

        // Estimate payload_size for pin limit & eviction planning before mutating memory.
        let rewrite = record.events.len() < persisted_count;
        let start_idx = if rewrite { 0 } else { persisted_count };
        let estimate = (|| -> Result<usize, CoreError> {
            let mut new_event_bytes = if rewrite { 0 } else { prev_event_bytes };
            for ev in &record.events[start_idx..] {
                new_event_bytes += serde_json::to_string(ev)?.len();
            }
            Ok(record.storage_payload_json()?.len() + new_event_bytes)
        })();
        let payload_size = match estimate {
            Ok(size) => size,
            Err(err) => return Err((err, Box::new(record))),
        };
        if payload_size > MAX_CAPTURE {
            return Err((
                CoreError::Validation("Capture exceeds 32 MiB storage limit".to_string()),
                Box::new(record),
            ));
        }

        if record.is_pinned() {
            let mut pinned_count = 1usize;
            let mut pinned_bytes = payload_size;
            for (id, existing) in &self.records {
                if id != &record_id && existing.is_pinned() {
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

        let (group_name, evict_ids) = {
            let is_inspected = {
                let ret = self.ensure_retention_index();
                Self::is_tls_allowlisted(&record, &ret.patterns)
            };
            let ret = self.ensure_retention_index();
            let group_name = if is_inspected { "inspected" } else { "limited" };
            let group = if is_inspected {
                &ret.inspected
            } else {
                &ret.limited
            };

            let new_order = if record.is_pinned() {
                None
            } else {
                Some((record.started_at, record_id.clone()))
            };

            let (max_records, max_bytes) = if is_inspected {
                (limits.inspected_records, inspected_max_bytes)
            } else {
                (limits.limited_records, limits.limited_bytes)
            };

            // Count and size after this save don't depend on eviction order, so the evictable
            // list is only copied and simulated when this save actually pushes the group over a
            // limit. Updating an existing capture (every SSE event) stays O(1) in retained records.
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
                (group_name, Vec::new())
            } else {
                let mut sim_count = group.ids.len();
                let mut sim_size = group.size;
                let mut sim_evictable = group.evictable.clone();

                if let Some(existing_order) = group.ids.get(&record_id) {
                    if existing_order == &new_order {
                        sim_size = sim_size
                            .saturating_add(payload_size)
                            .saturating_sub(prev_size);
                    } else {
                        if let Some(old_ord) = existing_order
                            && let Ok(pos) = sim_evictable.binary_search_by(|p| {
                                p.0.total_cmp(&old_ord.0).then_with(|| p.1.cmp(&old_ord.1))
                            })
                        {
                            sim_evictable.remove(pos);
                        }
                        sim_size = sim_size
                            .saturating_add(payload_size)
                            .saturating_sub(prev_size);
                        if let Some(ord) = &new_order {
                            let pos = sim_evictable
                                .binary_search_by(|p| {
                                    p.0.total_cmp(&ord.0).then_with(|| p.1.cmp(&ord.1))
                                })
                                .unwrap_or_else(|e| e);
                            sim_evictable.insert(pos, ord.clone());
                        }
                    }
                } else {
                    // Might have belonged to the other group previously
                    sim_count += 1;
                    sim_size = sim_size.saturating_add(payload_size);
                    if let Some(ord) = &new_order {
                        let pos = sim_evictable
                            .binary_search_by(|p| {
                                p.0.total_cmp(&ord.0).then_with(|| p.1.cmp(&ord.1))
                            })
                            .unwrap_or_else(|e| e);
                        sim_evictable.insert(pos, ord.clone());
                    }
                }

                let mut evict_ids = Vec::new();
                while !sim_evictable.is_empty() && (sim_count > max_records || sim_size > max_bytes)
                {
                    let (_, victim_id) = sim_evictable.remove(0);
                    let victim_size = if victim_id == record_id {
                        payload_size
                    } else {
                        self.record_sizes.get(&victim_id).copied().unwrap_or(0)
                    };
                    sim_count = sim_count.saturating_sub(1);
                    sim_size = sim_size.saturating_sub(victim_size);
                    evict_ids.push(victim_id);
                }
                (group_name, evict_ids)
            }
        };

        // Perform atomic SQLite write + eviction before updating memory
        let (written_size, written_events, written_event_bytes) = match self
            .storage
            .save_record_and_evict(&record, persisted_count, prev_event_bytes, &evict_ids)
        {
            Ok(written) => written,
            Err(err) => return Err((err, Box::new(record))),
        };

        // Commit succeeded -> apply exact retention + memory updates
        let new_order = if record.is_pinned() {
            None
        } else {
            Some((record.started_at, record_id.clone()))
        };
        let same_group_same_order = {
            let ret = self.ensure_retention_index();
            let group = if group_name == "inspected" {
                &ret.inspected
            } else {
                &ret.limited
            };
            group.ids.get(&record_id) == Some(&new_order)
        };

        if same_group_same_order {
            let ret = self.ensure_retention_index();
            let group = if group_name == "inspected" {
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
            let group = if group_name == "inspected" {
                &mut ret.inspected
            } else {
                &mut ret.limited
            };
            group.ids.insert(record_id.clone(), new_order.clone());
            group.size = group.size.saturating_add(written_size);
            if let Some(ord) = new_order {
                group.insert_order(ord);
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
        self.storage.delete_records(&victims)?;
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
            self.storage.delete_records(&ids)?;
            self.forget_records_in_memory(&ids);
            self.snapshot_rows_cache = None;
            self.snapshot_rows_dirty = None;
        }
        self.changed(None);
        Ok(ids.len())
    }

    /// Delete every retained live capture (`service.py:457-474`); config & archives stay intact.
    pub fn discard_captures(&mut self) -> Result<(), CoreError> {
        self.storage.discard_captures()?;
        self.records.clear();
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
        self.snapshot_rows_dirty = None;
        self.content_revision += 1;
        self.changed(None);
        Ok(())
    }

    /// Clear unpinned live captures on startup while preserving pinned records & named archives.
    pub fn clear_unpinned_captures(&mut self) -> Result<usize, CoreError> {
        let deleted = self.storage.clear_unpinned_captures()?;
        let unpinned: Vec<String> = self
            .record_order
            .iter()
            .filter(|id| !self.records.get(*id).is_some_and(CaptureRecord::is_pinned))
            .cloned()
            .collect();
        self.forget_records_in_memory(&unpinned);
        self.record_sizes
            .retain(|id, _| self.records.contains_key(id));
        self.event_rows
            .retain(|id, _| self.records.contains_key(id));
        self.retention = None;
        self.state_rows_cache = None;
        self.state_rows_dirty = None;
        self.snapshot_rows_cache = None;
        self.snapshot_rows_dirty = None;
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

    /// Build `(ordered_rows, app_icons)` for desktop UI snapshots, reusing unchanged `StateRow`s.
    pub fn snapshot_rows_and_icons(&mut self) -> (Vec<StateRow>, HashMap<String, String>) {
        if let Some(cache) = &self.snapshot_rows_cache
            && cache.revision == self.revision
        {
            return (cache.ordered_rows.clone(), cache.app_icons.clone());
        }

        let mut previous_rows = self
            .snapshot_rows_cache
            .take()
            .map(|c| c.rows)
            .unwrap_or_default();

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
                self.snapshot_rows_dirty.is_none()
                    || self
                        .snapshot_rows_dirty
                        .as_ref()
                        .is_some_and(|dirty| dirty.contains(*id))
                    || !previous_rows.contains_key(*id)
            })
            .cloned()
            .collect();

        let (changed_rows, _) = self.build_state_rows_for(&selected);
        let mut rows = HashMap::with_capacity(order.len());
        for row in changed_rows {
            rows.insert(row.id.clone(), row);
        }

        let mut ordered_rows = Vec::with_capacity(order.len());
        let mut app_icons = HashMap::new();
        for id in &order {
            if !rows.contains_key(id)
                && let Some(prev) = previous_rows.remove(id)
            {
                rows.insert(id.clone(), prev);
            }
            if let Some(row) = rows.get(id) {
                ordered_rows.push(row.clone());
            }
            if let Some(app) = self.records.get(id).and_then(|r| r.application.as_ref())
                && let (Some(app_id), Some(icon)) = (&app.id, &app.icon)
                && !icon.is_empty()
            {
                app_icons
                    .entry(app_id.clone())
                    .or_insert_with(|| icon.clone());
            }
        }

        self.snapshot_rows_cache = Some(SnapshotRowsCache {
            revision: self.revision,
            rows,
            ordered_rows: ordered_rows.clone(),
            app_icons: app_icons.clone(),
        });
        self.snapshot_rows_dirty = Some(HashSet::new());

        (ordered_rows, app_icons)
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
        let (lan_requests, prune) = self.lan_guard.summary(&mut self.settings, now);
        for conn_id in prune.closed_connection_ids {
            if !self.pending_closed_lan_connections.contains(&conn_id) {
                self.pending_closed_lan_connections.push(conn_id);
            }
        }
        if !prune.expired_ips.is_empty() {
            // Prune removed expired LAN devices from `settings`; persist without advancing
            // row revisions unless settings consumers observe the snapshot.
            let cfg = self.persisted_snapshot();
            self.storage.persist_config(&cfg)?;
        }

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
        let closed_connection_ids = self
            .lan_guard
            .connections_to_close_for_removed(&previous.lan_devices, &next.lan_devices);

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

        self.settings.tls_domains = snapshot.tls_domains.clone();
        self.folders = snapshot.folders.clone();
        self.scenarios = snapshot.scenarios.rules.clone();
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
            self.rules = prev_snapshot.rules;
            self.folders = prev_snapshot.folders;
            self.traffic_tools = prev_snapshot.traffic_tools;
            self.scenarios = prev_snapshot.scenarios.rules;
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
        self.snapshot_rows_dirty = None;
        self.snapshot_rows_cache = None;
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
        if changed {
            self.snapshot_rows_dirty = None;
            self.snapshot_rows_cache = None;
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
        if changed {
            self.snapshot_rows_dirty = None;
            self.snapshot_rows_cache = None;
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
            self.snapshot_rows_cache = None;
            self.snapshot_rows_dirty = None;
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
        scenarios::make_fixture(record, name, timed_sse)
    }

    // -----------------------------------------------------------------------
    // Pending Breakpoint Gates
    // -----------------------------------------------------------------------

    /// Insert a new pending breakpoint gate and mark its capture record `"paused"`.
    pub fn insert_pending_gate(&mut self, gate: PendingGate, original: Value) {
        let token = gate.token.clone();
        if let Some(rec) = self.records.get_mut(&gate.record_id) {
            rec.state = "paused".to_string();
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
