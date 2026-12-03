//! SQLite WAL persistence for Streamglass configuration, live captures, SSE events,
//! and immutable named capture session archives (`backend/service.py` & `backend/capture_sessions.py`).

use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::models::{
    self, CaptureAnnotation, CaptureRecord, CaptureSessionArchiveHeader, CaptureSessionDetail,
    CaptureSessionMeta, CaptureSessionRecordRow, CodecProfile, CoreError, DEFAULT_PROXY_PORT,
    MAX_CAPTURE, ProductivityConfig, Rule, RuleFolder, SSL_INTERRUPTION_REASON, ScenarioConfig,
    Settings, SseEvent, TrafficRulesConfig, VALID_RECORD_STATES,
};

pub const MAX_SESSIONS: usize = 64;
pub const MAX_SESSION_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_STORAGE_BYTES: usize = 1024 * 1024 * 1024;
pub const MAX_ARCHIVE_RECORD_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_ARCHIVE_WIRE_BYTES: usize = MAX_SESSION_BYTES + 65536;

/// All 9 config keys persisted atomically in `config` (`service.py:315`).
#[derive(Debug, Clone)]
pub struct PersistedConfig {
    pub settings: Settings,
    pub rules: Vec<Rule>,
    pub rules_revision: u64,
    pub folders: Vec<RuleFolder>,
    pub traffic_tools: TrafficRulesConfig,
    pub traffic_tools_revision: u64,
    pub scenarios: Vec<ScenarioConfig>,
    pub codecs: Vec<CodecProfile>,
    pub productivity: ProductivityConfig,
}

/// Live capture records and per-record storage accounting loaded at startup.
#[derive(Debug, Clone)]
pub struct LoadedCaptures {
    pub records: Vec<CaptureRecord>,
    pub record_sizes: HashMap<String, usize>,
    pub event_rows: HashMap<String, (usize, usize)>,
}

/// SQLite WAL database handle owning `captures.sqlite3`.
pub struct Storage {
    conn: Connection,
    db_path: PathBuf,
}

impl Debug for Storage {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Storage")
            .field("db_path", &self.db_path)
            .finish()
    }
}

impl Storage {
    /// Open or initialize `{data_dir}/captures.sqlite3` with WAL mode and 0700 permissions.
    pub fn open(data_dir: &Path) -> Result<Self, CoreError> {
        std::fs::create_dir_all(data_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
        }

        let db_path = data_dir.join("captures.sqlite3");
        let conn = Connection::open(&db_path)?;
        Self::init_conn(&conn)?;
        Ok(Self { conn, db_path })
    }

    /// Open an in-memory SQLite database (useful for isolated unit tests).
    pub fn open_in_memory() -> Result<Self, CoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(&conn)?;
        Ok(Self {
            conn,
            db_path: PathBuf::from(":memory:"),
        })
    }

    fn init_conn(conn: &Connection) -> Result<(), CoreError> {
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS config (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS records (
                id TEXT PRIMARY KEY,
                started REAL,
                payload TEXT
            );
            CREATE TABLE IF NOT EXISTS events (
                record TEXT NOT NULL,
                seq INTEGER NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY(record, seq)
            );
            CREATE TABLE IF NOT EXISTS capture_sessions (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                created REAL NOT NULL,
                count INTEGER NOT NULL,
                bytes INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS session_records (
                session TEXT NOT NULL,
                id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY(session, id)
            );
            ",
        )?;
        Ok(())
    }

    /// Path to the backing SQLite database file (or `:memory:`).
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Open a separate read-only connection to an initialized file-backed capture database.
    /// In-memory fixtures must use their existing connection.
    pub fn open_archive_reader(db_path: &Path) -> Result<Option<Self>, CoreError> {
        if db_path == Path::new(":memory:") {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        Ok(Some(Self {
            conn,
            db_path: db_path.to_owned(),
        }))
    }

    /// Expose raw connection reference for testing/diagnostics.
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Load all 9 config keys from `config`, applying defaults and legacy migrations
    /// (`service.py:236-262`).
    pub fn load_config(
        &self,
        default_proxy_port: Option<u16>,
    ) -> Result<PersistedConfig, CoreError> {
        let mut stmt = self.conn.prepare("SELECT key, value FROM config")?;
        let rows = stmt.query_map([], |row| {
            let k: String = row.get(0)?;
            let v: String = row.get(1)?;
            Ok((k, v))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (k, v) = row?;
            map.insert(k, v);
        }

        let mut settings = Settings {
            proxy_port: default_proxy_port.unwrap_or(DEFAULT_PROXY_PORT),
            ..Settings::default()
        };
        if let Some(raw) = map.get("settings") {
            let Value::Object(mut overlay) = serde_json::from_str::<Value>(raw)? else {
                return Err(CoreError::Validation("Invalid settings JSON".to_string()));
            };
            if let Some(legacy_mib) = overlay.remove("inspectedStorageMib") {
                overlay
                    .entry("inspectedStorageMiB".to_string())
                    .or_insert(legacy_mib);
            }
            let mut base = serde_json::to_value(&settings)?;
            if let Some(base_obj) = base.as_object_mut() {
                for (k, v) in overlay {
                    base_obj.insert(k, v);
                }
            }
            settings = serde_json::from_value(base)?;
        }

        let rules: Vec<Rule> = match map.get("rules") {
            Some(raw) => serde_json::from_str(raw)?,
            None => Vec::new(),
        };
        let rules_revision = parse_revision(map.get("rulesRevision").map(String::as_str));

        let folders: Vec<RuleFolder> = match map.get("folders") {
            Some(raw) => serde_json::from_str(raw)?,
            None => Vec::new(),
        };

        let traffic_tools: TrafficRulesConfig = match map.get("trafficTools") {
            Some(raw) => serde_json::from_str(raw)?,
            None => TrafficRulesConfig::default(),
        };
        let traffic_tools_revision =
            parse_revision(map.get("trafficToolsRevision").map(String::as_str));

        let scenarios: Vec<ScenarioConfig> = match map.get("scenarios") {
            Some(raw) => serde_json::from_str(raw)?,
            None => Vec::new(),
        };

        let codecs: Vec<CodecProfile> = match map.get("codecs") {
            Some(raw) => serde_json::from_str(raw)?,
            None => Vec::new(),
        };

        let productivity: ProductivityConfig = match map.get("productivity") {
            Some(raw) => {
                let val: Value = serde_json::from_str(raw)?;
                ProductivityConfig::from_legacy_value(val)?
            }
            None => ProductivityConfig::default(),
        };

        Ok(PersistedConfig {
            settings,
            rules,
            rules_revision,
            folders,
            traffic_tools,
            traffic_tools_revision,
            scenarios,
            codecs,
            productivity,
        })
    }

    /// Atomically write all 9 config keys inside a single transaction (`service.py:314-316`).
    /// Rolls back automatically if any write fails.
    pub fn persist_config(&mut self, cfg: &PersistedConfig) -> Result<(), CoreError> {
        let entries = [
            ("settings", serde_json::to_string(&cfg.settings)?),
            ("rules", serde_json::to_string(&cfg.rules)?),
            ("rulesRevision", serde_json::to_string(&cfg.rules_revision)?),
            ("folders", serde_json::to_string(&cfg.folders)?),
            ("trafficTools", serde_json::to_string(&cfg.traffic_tools)?),
            (
                "trafficToolsRevision",
                serde_json::to_string(&cfg.traffic_tools_revision)?,
            ),
            ("scenarios", serde_json::to_string(&cfg.scenarios)?),
            ("codecs", serde_json::to_string(&cfg.codecs)?),
            ("productivity", serde_json::to_string(&cfg.productivity)?),
        ];
        let tx = self.conn.transaction()?;
        {
            let mut stmt = tx.prepare("INSERT OR REPLACE INTO config VALUES (?1, ?2)")?;
            for (key, value) in &entries {
                stmt.execute(params![key, value])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Load retained records, sizes, and SSE event rows from SQLite.
    pub fn load_live_captures(&mut self) -> Result<LoadedCaptures, CoreError> {
        let mut records_vec: Vec<CaptureRecord> = Vec::new();
        let mut record_ids = HashSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, payload FROM records ORDER BY started DESC")?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let payload: String = row.get(1)?;
                Ok((id, payload))
            })?;
            for row in rows {
                let (id, payload) = row?;
                let rec: CaptureRecord = serde_json::from_str(&payload)?;
                record_ids.insert(id);
                records_vec.push(rec);
            }
        }

        let mut record_sizes = HashMap::with_capacity(record_ids.len());
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, length(CAST(payload AS BLOB)) FROM records")?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let size: i64 = row.get(1)?;
                Ok((id, size.max(0) as usize))
            })?;
            for row in rows {
                let (id, size) = row?;
                if record_ids.contains(&id) {
                    record_sizes.insert(id, size);
                }
            }
        }

        let mut event_rows = HashMap::new();
        let mut event_records_to_load = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT record, COUNT(*), COALESCE(SUM(length(CAST(payload AS BLOB))), 0) \
                 FROM events GROUP BY record",
            )?;
            let rows = stmt.query_map([], |row| {
                let record_id: String = row.get(0)?;
                let count: i64 = row.get(1)?;
                let size: i64 = row.get(2)?;
                Ok((record_id, count.max(0) as usize, size.max(0) as usize))
            })?;
            for row in rows {
                let (record_id, count, size) = row?;
                if !record_ids.contains(&record_id) {
                    continue;
                }
                event_rows.insert(record_id.clone(), (count, size));
                let total = record_sizes
                    .get(&record_id)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(size);
                record_sizes.insert(record_id.clone(), total);
                event_records_to_load.push(record_id);
            }
        }

        if !event_records_to_load.is_empty() {
            let mut events_by_record: HashMap<String, Vec<SseEvent>> = HashMap::new();
            let mut stmt = self
                .conn
                .prepare("SELECT payload FROM events WHERE record=?1 ORDER BY seq")?;
            for record_id in &event_records_to_load {
                let rows = stmt.query_map(params![record_id], |row| row.get::<_, String>(0))?;
                let mut list = Vec::new();
                for row in rows {
                    let ev: SseEvent = serde_json::from_str(&row?)?;
                    list.push(ev);
                }
                events_by_record.insert(record_id.clone(), list);
            }
            for rec in &mut records_vec {
                if let Some(ev) = events_by_record.remove(&rec.id) {
                    rec.events = ev;
                }
            }
        }

        // Legacy tunnel migration (`service.py:301-305`)
        for rec in &mut records_vec {
            if rec.kind == "tunnel" && rec.error.as_deref() == Some(SSL_INTERRUPTION_REASON) {
                rec.error = None;
                rec.state = "interrupted".to_string();
                rec.interruption_reason = Some(SSL_INTERRUPTION_REASON.to_string());
                let payload = rec.storage_payload_json()?;
                self.conn.execute(
                    "INSERT OR REPLACE INTO records VALUES (?1, ?2, ?3)",
                    params![rec.id, rec.started_at, payload],
                )?;
                let event_bytes = event_rows.get(&rec.id).map_or(0, |(_, s)| *s);
                record_sizes.insert(rec.id.clone(), payload.len().saturating_add(event_bytes));
            }
        }

        Ok(LoadedCaptures {
            records: records_vec,
            record_sizes,
            event_rows,
        })
    }

    /// Persist a capture record, append new SSE event rows (or rewrite on shrink),
    /// and delete any evicted record IDs atomically in one transaction (`service.py:333-374`).
    pub fn save_record_and_evict(
        &mut self,
        record: &CaptureRecord,
        persisted_event_count: usize,
        prev_event_bytes: usize,
        evict_ids: &[String],
    ) -> Result<(usize, usize, usize), CoreError> {
        let rewrite = record.events.len() < persisted_event_count;
        let start_idx = if rewrite { 0 } else { persisted_event_count };
        let mut event_bytes = if rewrite { 0 } else { prev_event_bytes };

        let mut serialized_new_events =
            Vec::with_capacity(record.events.len().saturating_sub(start_idx));
        for ev in &record.events[start_idx..] {
            let s = serde_json::to_string(ev)?;
            event_bytes += s.len();
            serialized_new_events.push(s);
        }

        let payload = record.storage_payload_json()?;
        let payload_size = payload.len() + event_bytes;
        if payload_size > MAX_CAPTURE {
            return Err(CoreError::Validation(
                "Capture exceeds 32 MiB storage limit".to_string(),
            ));
        }

        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO records VALUES (?1, ?2, ?3)",
            params![record.id, record.started_at, payload],
        )?;
        if rewrite {
            tx.execute("DELETE FROM events WHERE record=?1", params![record.id])?;
        }
        if !serialized_new_events.is_empty() {
            let mut stmt = tx.prepare("INSERT OR REPLACE INTO events VALUES (?1, ?2, ?3)")?;
            for (idx, item) in serialized_new_events.iter().enumerate() {
                stmt.execute(params![record.id, (start_idx + idx) as i64, item])?;
            }
        }
        for evict_id in evict_ids {
            tx.execute("DELETE FROM records WHERE id=?1", params![evict_id])?;
            tx.execute("DELETE FROM events WHERE record=?1", params![evict_id])?;
        }
        tx.commit()?;

        Ok((payload_size, record.events.len(), event_bytes))
    }

    /// Delete specific live capture records and their event rows in one transaction.
    pub fn delete_records(&mut self, ids: &[String]) -> Result<(), CoreError> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        {
            let mut del_rec = tx.prepare("DELETE FROM records WHERE id=?1")?;
            let mut del_ev = tx.prepare("DELETE FROM events WHERE record=?1")?;
            for id in ids {
                del_rec.execute(params![id])?;
                del_ev.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Delete every live capture record and event row, keeping config and saved archives
    /// (`service.py:457-462`).
    pub fn discard_captures(&mut self) -> Result<(), CoreError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM records", [])?;
        tx.execute("DELETE FROM events", [])?;
        tx.commit()?;
        self.conn.execute_batch("VACUUM;")?;
        Ok(())
    }

    /// Clear unpinned live captures on startup while preserving pinned records and named archives.
    pub fn clear_unpinned_captures(&mut self) -> Result<usize, CoreError> {
        let mut to_delete = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT id, payload FROM records")?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let payload: String = row.get(1)?;
                Ok((id, payload))
            })?;
            for row in rows {
                let (id, payload) = row?;
                let pinned = serde_json::from_str::<Value>(&payload)
                    .ok()
                    .and_then(|v| v.get("pinned").and_then(Value::as_bool))
                    .unwrap_or(false);
                if !pinned {
                    to_delete.push(id);
                }
            }
        }
        let deleted = to_delete.len();
        if deleted > 0 {
            self.delete_records(&to_delete)?;
            self.conn.execute_batch("VACUUM;")?;
        }
        Ok(deleted)
    }

    /// Startup live-capture clearing (`__main__.py:18-20`, preserving named archives and
    /// optionally pinned records).
    pub fn startup_cleanup(
        &mut self,
        keep_captures: bool,
        preserve_pinned: bool,
    ) -> Result<usize, CoreError> {
        if keep_captures {
            return Ok(0);
        }
        if preserve_pinned {
            self.clear_unpinned_captures()
        } else {
            self.discard_captures()?;
            Ok(0)
        }
    }

    /// Shutdown live-capture cleanup (`__main__.py:63-67`).
    pub fn shutdown_cleanup(&mut self, keep_captures: bool) -> Result<(), CoreError> {
        if !keep_captures {
            self.discard_captures()?;
        }
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Named Capture Sessions / Archives (backend/capture_sessions.py)
    // -----------------------------------------------------------------------

    fn session_capacity_check_conn(conn: &Connection, new_size: usize) -> Result<(), CoreError> {
        let (count, total): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM capture_sessions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let count_usize = count.max(0) as usize;
        let total_usize = total.max(0) as usize;
        if count_usize >= MAX_SESSIONS
            || total_usize.saturating_add(new_size) > MAX_STORAGE_BYTES
            || new_size > MAX_SESSION_BYTES
        {
            return Err(CoreError::Validation(
                "Saved sessions allow 64 archives, 256 MiB per archive, and 1 GiB total. Export \
                 or delete an older session first."
                    .to_string(),
            ));
        }
        Ok(())
    }

    /// Save 1..=1000 retained captures into an immutable named archive
    /// (`capture_sessions.py:120-136`).
    pub fn save_session(
        &mut self,
        name: &str,
        records: &[CaptureRecord],
    ) -> Result<CaptureSessionMeta, CoreError> {
        let clean_name = validate_session_name(name)?;
        if records.is_empty() || records.len() > 1000 {
            return Err(CoreError::Validation(
                "Save requires 1..1000 retained captures".to_string(),
            ));
        }

        let mut sorted: Vec<&CaptureRecord> = records.iter().collect();
        sorted.sort_by(|a, b| {
            a.started_at
                .total_cmp(&b.started_at)
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut payloads = Vec::with_capacity(sorted.len());
        let mut total_size = 0usize;
        for rec in &sorted {
            let exported = rec.exported();
            let json = serde_json::to_string(&exported)?;
            total_size += json.len();
            payloads.push((rec.id.as_str(), json));
        }

        let session_id = Uuid::new_v4().to_string();
        let created = now_epoch_secs();
        let count = payloads.len();

        let tx = self.conn.transaction()?;
        Self::session_capacity_check_conn(&tx, total_size)?;
        tx.execute(
            "INSERT INTO capture_sessions VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                session_id,
                clean_name,
                created,
                count as i64,
                total_size as i64
            ],
        )?;
        {
            let mut stmt = tx.prepare("INSERT INTO session_records VALUES (?1, ?2, ?3, ?4)")?;
            for (ordinal, (rec_id, payload)) in payloads.iter().enumerate() {
                stmt.execute(params![session_id, rec_id, (ordinal + 1) as i64, payload])?;
            }
        }
        tx.commit()?;

        self.get_session_meta(&session_id)
    }

    /// Fetch metadata for a saved session archive by ID.
    pub fn get_session_meta(&self, session_id: &str) -> Result<CaptureSessionMeta, CoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, name, created, count, bytes FROM capture_sessions WHERE id=?1",
                params![session_id],
                |row| {
                    Ok(CaptureSessionMeta {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        created_at: row.get(2)?,
                        record_count: row.get::<_, i64>(3)?.max(0) as usize,
                        bytes: row.get::<_, i64>(4)?.max(0) as usize,
                    })
                },
            )
            .optional()?;
        row.ok_or_else(|| CoreError::NotFound("Saved session not found".to_string()))
    }

    /// List saved sessions newest first (`capture_sessions.py:137-138`).
    pub fn list_sessions(&self) -> Result<Vec<CaptureSessionMeta>, CoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, created, count, bytes FROM capture_sessions ORDER BY created DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(CaptureSessionMeta {
                id: row.get(0)?,
                name: row.get(1)?,
                created_at: row.get(2)?,
                record_count: row.get::<_, i64>(3)?.max(0) as usize,
                bytes: row.get::<_, i64>(4)?.max(0) as usize,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Load a read-only archive summary with projected row fields (`capture_sessions.py:150-154`).
    pub fn load_session(&self, session_id: &str) -> Result<CaptureSessionDetail, CoreError> {
        let meta = self.get_session_meta(session_id)?;
        let mut stmt = self
            .conn
            .prepare("SELECT payload FROM session_records WHERE session=?1 ORDER BY ordinal")?;
        let rows = stmt.query_map(params![session_id], |row| row.get::<_, String>(0))?;
        let mut records = Vec::new();
        for row in rows {
            let rec: CaptureRecord = serde_json::from_str(&row?)?;
            records.push(CaptureSessionRecordRow {
                id: Some(rec.id),
                url: Some(rec.url),
                method: Some(rec.method),
                status_code: rec.status_code,
                device: Some(rec.device),
                started_at: Some(rec.started_at),
                ended_at: rec.ended_at,
                duration_ms: rec.duration_ms,
                state: Some(rec.state),
                event_count: Some(rec.event_count),
                error: rec.error,
                interruption_reason: rec.interruption_reason,
                kind: Some(rec.kind),
                is_encrypted: rec.is_encrypted,
                ssl_inspected: rec.ssl_inspected,
                host: rec.host,
                port: rec.port,
                application: rec.application,
                annotation: rec.annotation,
                pinned: rec.pinned,
                is_sse: rec.is_sse,
                device_id: rec.device_id,
                device_name: rec.device_name,
            });
        }
        Ok(CaptureSessionDetail {
            meta,
            records,
            read_only: true,
        })
    }

    /// Load a single archived record with `"archiveSnapshot": true`
    /// (`capture_sessions.py:156-161`).
    pub fn load_session_record(
        &self,
        session_id: &str,
        record_id: &str,
    ) -> Result<Value, CoreError> {
        let _ = self.get_session_meta(session_id)?;
        let payload: Option<String> = self
            .conn
            .query_row(
                "SELECT payload FROM session_records WHERE session=?1 AND id=?2",
                params![session_id, record_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(payload) = payload else {
            return Err(CoreError::NotFound("Not Found".to_string()));
        };
        let mut value: Value = serde_json::from_str(&payload)?;
        if let Some(obj) = value.as_object_mut() {
            obj.insert("archiveSnapshot".to_string(), Value::Bool(true));
        }
        Ok(value)
    }

    /// Rename an existing saved session.
    pub fn rename_session(
        &mut self,
        session_id: &str,
        new_name: &str,
    ) -> Result<CaptureSessionMeta, CoreError> {
        let clean_name = validate_session_name(new_name)?;
        let updated = self.conn.execute(
            "UPDATE capture_sessions SET name=?1 WHERE id=?2",
            params![clean_name, session_id],
        )?;
        if updated == 0 {
            return Err(CoreError::NotFound("Saved session not found".to_string()));
        }
        self.get_session_meta(session_id)
    }

    /// Delete a saved session and its records atomically (`capture_sessions.py:143-149`).
    pub fn delete_session(&mut self, session_id: &str) -> Result<(), CoreError> {
        let _ = self.get_session_meta(session_id)?;
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM session_records WHERE session=?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM capture_sessions WHERE id=?1",
            params![session_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Write a v2 NDJSON archive stream from one database snapshot and return its metadata.
    pub fn write_session_v2_ndjson(
        &self,
        session_id: &str,
        writer: &mut dyn Write,
    ) -> Result<CaptureSessionMeta, CoreError> {
        let snapshot = self.conn.unchecked_transaction()?;
        let meta = self.get_session_meta(session_id)?;
        let header = CaptureSessionArchiveHeader {
            format: "streamglass-session".to_string(),
            version: 2,
            name: meta.name.clone(),
            record_count: meta.record_count,
        };
        let header_line = serde_json::to_string(&header)?;
        writer.write_all(header_line.as_bytes())?;
        writer.write_all(b"\n")?;

        {
            let mut stmt = snapshot
                .prepare("SELECT payload FROM session_records WHERE session=?1 ORDER BY ordinal")?;
            let rows = stmt.query_map(params![session_id], |row| row.get::<_, String>(0))?;
            for row in rows {
                let payload = row?;
                writer.write_all(payload.as_bytes())?;
                writer.write_all(b"\n")?;
            }
        }
        writer.flush()?;
        snapshot.commit()?;
        Ok(meta)
    }

    /// Import a v2 NDJSON archive atomically (`capture_sessions.py:187-240`).
    /// Never modifies live captures or configuration.
    pub fn import_session_v2_ndjson(
        &mut self,
        reader: &mut dyn std::io::BufRead,
    ) -> Result<CaptureSessionMeta, CoreError> {
        use std::io::{BufRead as _, Read};

        let mut total_wire = 0usize;
        let mut header: Option<CaptureSessionArchiveHeader> = None;
        let mut record_count = 0usize;
        let mut size = 0usize;
        let mut ids = HashSet::new();
        let mut buf = Vec::new();
        let max_line_read = (MAX_ARCHIVE_RECORD_BYTES + 3) as u64;
        let session_id = Uuid::new_v4().to_string();
        let created = now_epoch_secs();
        let tx = self.conn.transaction()?;
        Self::session_capacity_check_conn(&tx, 0)?;

        loop {
            buf.clear();
            let n = Read::take(&mut *reader, max_line_read).read_until(b'\n', &mut buf)?;
            if n == 0 {
                break;
            }
            total_wire += n;
            if total_wire > MAX_ARCHIVE_WIRE_BYTES {
                return Err(CoreError::Validation(
                    "Session import exceeds 256 MiB".to_string(),
                ));
            }
            let raw_line = match buf.last() {
                Some(b'\n') => &buf[..buf.len() - 1],
                _ => &buf[..],
            };
            let raw_line = match raw_line.last() {
                Some(b'\r') => &raw_line[..raw_line.len() - 1],
                _ => raw_line,
            };
            if raw_line.len() > MAX_ARCHIVE_RECORD_BYTES {
                return Err(CoreError::Validation(
                    "A capture line exceeds the 32 MiB record limit".to_string(),
                ));
            }
            if raw_line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }

            let mut val: Value = serde_json::from_slice(raw_line)
                .map_err(|_| CoreError::Validation("Invalid session JSON".to_string()))?;

            let Some(hdr) = header.as_ref() else {
                let Some(obj) = val.as_object() else {
                    return Err(CoreError::Validation(
                        "Choose a Streamglass .sgsession archive (version 2)".to_string(),
                    ));
                };
                let format_ok =
                    obj.get("format").and_then(Value::as_str) == Some("streamglass-session");
                let version_ok = obj.get("version").and_then(Value::as_u64) == Some(2);
                let count_val = obj.get("recordCount").and_then(Value::as_u64);
                let Some(record_count) = count_val.filter(|&c| (1..=1000).contains(&c)) else {
                    return Err(CoreError::Validation(
                        "Choose a Streamglass .sgsession archive (version 2)".to_string(),
                    ));
                };
                if !format_ok || !version_ok {
                    return Err(CoreError::Validation(
                        "Choose a Streamglass .sgsession archive (version 2)".to_string(),
                    ));
                }
                let name = obj.get("name").and_then(Value::as_str).ok_or_else(|| {
                    CoreError::Validation("Session name must contain 1..100 characters".to_string())
                })?;
                let clean_name = validate_session_name(name)?;
                header = Some(CaptureSessionArchiveHeader {
                    format: "streamglass-session".to_string(),
                    version: 2,
                    name: clean_name.clone(),
                    record_count: record_count as usize,
                });
                tx.execute(
                    "INSERT INTO capture_sessions VALUES (?1, ?2, ?3, 0, 0)",
                    params![session_id, clean_name, created],
                )?;
                continue;
            };

            let expected_count = hdr.record_count;
            let validated = validate_archive_record(&mut val)?;
            let Some(id) = validated
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                return Err(CoreError::Validation("Invalid capture id".to_string()));
            };
            if ids.contains(&id) || record_count >= expected_count {
                return Err(CoreError::Validation(
                    "Duplicate captures or incorrect archive record count".to_string(),
                ));
            }
            let payload = serde_json::to_string(&val).map_err(|_| {
                CoreError::Validation("Unsupported session value or nesting depth".to_string())
            })?;
            if payload.len() > MAX_ARCHIVE_RECORD_BYTES {
                return Err(CoreError::Validation(
                    "Normalized capture exceeds the 32 MiB record limit".to_string(),
                ));
            }
            ids.insert(id.clone());
            size = size.saturating_add(payload.len());
            if size > MAX_SESSION_BYTES {
                return Err(CoreError::Validation(
                    "Session import exceeds 256 MiB".to_string(),
                ));
            }
            tx.execute(
                "INSERT INTO session_records VALUES (?1, ?2, ?3, ?4)",
                params![session_id, id, record_count as i64, payload],
            )?;
            record_count += 1;
        }

        let Some(hdr) = header else {
            return Err(CoreError::Validation(
                "Session file ended before all captures arrived".to_string(),
            ));
        };
        if record_count != hdr.record_count {
            return Err(CoreError::Validation(
                "Session file ended before all captures arrived".to_string(),
            ));
        }

        let total: i64 = tx.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM capture_sessions WHERE id != ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        if (total.max(0) as usize).saturating_add(size) > MAX_STORAGE_BYTES {
            return Err(CoreError::Validation(
                "Saved sessions allow 64 archives, 256 MiB per archive, and 1 GiB total. Export or delete an older session first.".to_string(),
            ));
        }
        tx.execute(
            "UPDATE capture_sessions SET count=?2, bytes=?3 WHERE id=?1",
            params![session_id, record_count as i64, size as i64],
        )?;
        tx.commit()?;

        self.get_session_meta(&session_id)
    }

    /// Write version-1 export-all JSON matching `GET /api/export-all` (`api.py:523-542`).
    pub fn write_export_all_v1_json(
        &self,
        records: &[&CaptureRecord],
        writer: &mut dyn Write,
    ) -> Result<(), CoreError> {
        write_export_all_v1_json(records, writer)
    }
}

/// Write version-1 export-all JSON without needing the storage handle, so callers can snapshot
/// records under the engine lock and serialize after releasing it.
pub fn write_export_all_v1_json(
    records: &[&CaptureRecord],
    writer: &mut dyn Write,
) -> Result<(), CoreError> {
    let mut sorted: Vec<&CaptureRecord> = records.to_vec();
    sorted.sort_by(|a, b| a.started_at.total_cmp(&b.started_at));

    let mut header_map = Map::new();
    header_map.insert(
        "format".to_string(),
        Value::String("streamglass-session".to_string()),
    );
    header_map.insert("version".to_string(), Value::Number(1.into()));
    header_map.insert(
        "exportedAt".to_string(),
        Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)),
    );
    header_map.insert(
        "recordCount".to_string(),
        Value::Number(sorted.len().into()),
    );

    let header_json = serde_json::to_string(&Value::Object(header_map))?;
    let prefix = format!(
        "{}, \"records\": [\n",
        &header_json[..header_json.len() - 1]
    );
    writer.write_all(prefix.as_bytes())?;
    for (idx, rec) in sorted.iter().enumerate() {
        if idx > 0 {
            writer.write_all(b",\n")?;
        }
        let exported = rec.exported();
        let item_json = serde_json::to_string(&exported)?;
        writer.write_all(item_json.as_bytes())?;
    }
    writer.write_all(b"\n]}\n")?;
    writer.flush()?;
    Ok(())
}

/// Validate and trim a capture session archive name (1..=100 characters).
pub fn validate_session_name(value: &str) -> Result<String, CoreError> {
    let trimmed = value.trim();
    let count = trimmed.chars().count();
    if count == 0 || count > 100 {
        return Err(CoreError::Validation(
            "Session name must contain 1..100 characters".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Exact port of `capture_sessions.py:47-113`.
/// Mutates `value` in place to strip `application.icon`.
pub fn validate_archive_record(value: &mut Value) -> Result<&Map<String, Value>, CoreError> {
    let Some(obj) = value.as_object_mut() else {
        return Err(CoreError::Validation("Invalid capture record".to_string()));
    };

    for (key, max_len) in [("id", 128), ("url", 16384), ("method", 64), ("device", 256)] {
        let Some(s) = obj.get(key).and_then(Value::as_str) else {
            return Err(CoreError::Validation(format!("Invalid capture {key}")));
        };
        if s.is_empty() || s.chars().count() > max_len {
            return Err(CoreError::Validation(format!("Invalid capture {key}")));
        }
    }

    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("request");
    let kind_valid = if obj.contains_key("kind") {
        obj.get("kind").and_then(Value::as_str).is_some() && matches!(kind, "request" | "tunnel")
    } else {
        true
    };
    let state = obj.get("state").and_then(Value::as_str);
    if !kind_valid || !state.is_some_and(|s| VALID_RECORD_STATES.contains(&s)) {
        return Err(CoreError::Validation(
            "Invalid capture state or kind".to_string(),
        ));
    }

    for key in ["startedAt", "endedAt", "durationMs"] {
        match obj.get(key) {
            None | Some(Value::Null) => {
                if key == "startedAt" {
                    return Err(CoreError::Validation("Invalid capture timing".to_string()));
                }
            }
            Some(Value::Number(n)) => {
                let Some(f) = n.as_f64() else {
                    return Err(CoreError::Validation("Invalid capture timing".to_string()));
                };
                if !f.is_finite() || f < 0.0 {
                    return Err(CoreError::Validation("Invalid capture timing".to_string()));
                }
            }
            Some(_) => {
                return Err(CoreError::Validation("Invalid capture timing".to_string()));
            }
        }
    }

    for key in [
        "pinned",
        "isEncrypted",
        "sslInspected",
        "isSSE",
        "clientIsLocal",
    ] {
        if let Some(v) = obj.get(key)
            && !v.is_boolean()
        {
            return Err(CoreError::Validation(format!("Invalid capture {key}")));
        }
    }

    for key in ["error", "interruptionReason", "host", "captureWarning"] {
        if let Some(v) = obj.get(key)
            && !v.is_null()
            && !v.is_string()
        {
            return Err(CoreError::Validation(format!("Invalid capture {key}")));
        }
    }

    for key in ["deviceId", "deviceName", "deviceKind"] {
        if let Some(v) = obj.get(key)
            && !v.is_null()
        {
            let Some(s) = v.as_str() else {
                return Err(CoreError::Validation(format!("Invalid capture {key}")));
            };
            if s.chars().count() > 256 {
                return Err(CoreError::Validation(format!("Invalid capture {key}")));
            }
        }
    }

    if let Some(ann_val) = obj.get("annotation") {
        let ann: CaptureAnnotation = serde_json::from_value(ann_val.clone()).map_err(|_| {
            CoreError::Validation("Expected note and a supported highlight color".to_string())
        })?;
        // Ensure exact keys `{"note", "color"}`
        let Some(ann_obj) = ann_val.as_object() else {
            return Err(CoreError::Validation(
                "Expected note and a supported highlight color".to_string(),
            ));
        };
        if ann_obj.len() != 2 || !ann_obj.contains_key("note") || !ann_obj.contains_key("color") {
            return Err(CoreError::Validation(
                "Expected note and a supported highlight color".to_string(),
            ));
        }
        models::validate_annotation(&ann)?;
    }

    if let Some(ec) = obj.get("eventCount") {
        let ok = ec.as_u64().is_some();
        if !ok {
            return Err(CoreError::Validation("Invalid event count".to_string()));
        }
    }

    for source in ["request", "response"] {
        let Some(msg_val) = obj.get(source) else {
            continue;
        };
        if msg_val.is_null() {
            continue;
        }
        let Some(msg) = msg_val.as_object() else {
            return Err(CoreError::Validation("Invalid capture message".to_string()));
        };
        if let Some(headers_val) = msg.get("headers") {
            let Some(headers) = headers_val.as_array() else {
                return Err(CoreError::Validation("Invalid capture headers".to_string()));
            };
            if headers.len() > 1000 {
                return Err(CoreError::Validation("Invalid capture headers".to_string()));
            }
            for pair in headers {
                let Some(arr) = pair.as_array() else {
                    return Err(CoreError::Validation("Invalid capture headers".to_string()));
                };
                if arr.len() != 2 || !arr[0].is_string() || !arr[1].is_string() {
                    return Err(CoreError::Validation("Invalid capture headers".to_string()));
                }
            }
        }
        for key in [
            "body",
            "bodyBase64",
            "url",
            "method",
            "bodyUnavailableReason",
        ] {
            if let Some(v) = msg.get(key)
                && !v.is_string()
            {
                return Err(CoreError::Validation(
                    "Invalid captured body or request".to_string(),
                ));
            }
        }
        if let Some(v) = msg.get("bodyUnavailable")
            && !v.is_boolean()
        {
            return Err(CoreError::Validation("Invalid retention flag".to_string()));
        }
        if let Some(v) = msg.get("statusCode") {
            let Some(code) = v.as_u64() else {
                return Err(CoreError::Validation("Invalid response status".to_string()));
            };
            if !(100..=599).contains(&code) {
                return Err(CoreError::Validation("Invalid response status".to_string()));
            }
        }
    }

    if let Some(events_val) = obj.get("events") {
        let Some(events) = events_val.as_array() else {
            return Err(CoreError::Validation("Invalid SSE history".to_string()));
        };
        if events.len() > 10000 {
            return Err(CoreError::Validation("Invalid SSE history".to_string()));
        }
        for ev_val in events {
            let Some(ev) = ev_val.as_object() else {
                return Err(CoreError::Validation("Invalid SSE event".to_string()));
            };
            let Some(seq) = ev.get("sequence").and_then(Value::as_u64) else {
                return Err(CoreError::Validation("Invalid SSE event".to_string()));
            };
            if seq < 1 {
                return Err(CoreError::Validation("Invalid SSE event".to_string()));
            }
            for key in ["event", "data", "raw", "rawBase64"] {
                if let Some(v) = ev.get(key)
                    && !v.is_string()
                {
                    return Err(CoreError::Validation(
                        "Invalid SSE event content".to_string(),
                    ));
                }
            }
            if let Some(v) = ev.get("id")
                && !v.is_null()
                && !v.is_string()
            {
                return Err(CoreError::Validation("Invalid SSE event id".to_string()));
            }
            for key in ["receivedAt", "forwardedAt"] {
                if let Some(v) = ev.get(key)
                    && !v.is_null()
                {
                    let Some(f) = v.as_f64() else {
                        return Err(CoreError::Validation("Invalid SSE event time".to_string()));
                    };
                    if !f.is_finite() {
                        return Err(CoreError::Validation("Invalid SSE event time".to_string()));
                    }
                }
            }
        }
    }

    if let Some(diag) = obj.get("sseDiagnostics")
        && !diag.is_null()
        && !diag.is_object()
    {
        return Err(CoreError::Validation("Invalid SSE diagnostics".to_string()));
    }

    if let Some(logs) = obj.get("logs")
        && !logs.is_null()
        && !logs.is_array()
    {
        return Err(CoreError::Validation("Invalid capture logs".to_string()));
    }

    if let Some(app_val) = obj.get_mut("application")
        && !app_val.is_null()
    {
        let Some(app_obj) = app_val.as_object_mut() else {
            return Err(CoreError::Validation(
                "Invalid application metadata".to_string(),
            ));
        };
        if !app_obj.get("name").is_some_and(Value::is_string) {
            return Err(CoreError::Validation(
                "Invalid application metadata".to_string(),
            ));
        }
        // Imported icon URLs must not contact an external service while browsing an archive.
        app_obj.remove("icon");
    }

    Ok(obj)
}

fn parse_revision(raw: Option<&str>) -> u64 {
    let Some(s) = raw else {
        return 0;
    };
    if let Ok(n) = s.trim().parse::<u64>() {
        return n;
    }
    if let Ok(Value::Number(n)) = serde_json::from_str::<Value>(s)
        && let Some(u) = n.as_u64()
    {
        return u;
    }
    if let Ok(Value::String(inner)) = serde_json::from_str::<Value>(s)
        && let Ok(n) = inner.parse::<u64>()
    {
        return n;
    }
    0
}

/// Current Unix timestamp in fractional seconds.
#[must_use]
pub fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
