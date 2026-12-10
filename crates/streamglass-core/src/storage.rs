//! SQLite WAL persistence for Streamglass configuration, live captures, SSE events,
//! and immutable named capture session archives (`backend/service.py` & `backend/capture_sessions.py`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::{Debug, Formatter, Result as FmtResult};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};
use parking_lot::{Condvar, Mutex, MutexGuard};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::body_store::{
    self, BODIES_SUBDIR, copy_spill_for_session, hydrate_message_from_disk, load_spilled_events,
    remove_session_spill_dir, remove_spill_files_for_id, sanitize_id_component,
};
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

/// Most queued operations the background writer commits in one transaction.
const WRITE_BATCH_MAX_OPS: usize = 1024;
/// How long the writer lingers after the first queued operation so that updates to the same
/// record (pending, then complete) coalesce before they reach SQLite.
const WRITE_BATCH_LINGER: Duration = Duration::from_millis(4);
/// Queued, unwritten bytes after which enqueueing blocks until the writer catches up, so a
/// stalled disk cannot grow the queue without bound.
const WRITE_QUEUE_MAX_BYTES: usize = 256 * 1024 * 1024;
/// Queued bytes after which [`WriteBackpressure::wait_for_capacity`] blocks. Callers wait here
/// before taking the engine lock, so the hard limit above (which blocks under the lock) is only
/// reached when many writers pass the soft check together.
const WRITE_QUEUE_SOFT_BYTES: usize = WRITE_QUEUE_MAX_BYTES / 2;
/// Ids per `DELETE ... WHERE id IN (...)` statement.
const DELETE_CHUNK: usize = 200;

/// One serialized capture record write handed to the background writer.
///
/// `events` holds the JSON of the newly stored SSE events; event `i` lands in row
/// `event_start + i`. `rewrite` first deletes every stored event row of the record.
/// A record payload the writer thread serializes itself, with the exact length of the result.
#[derive(Debug, Clone)]
pub struct LazyPayload {
    /// The record as it must be stored; `events` only matters for being empty or not.
    pub record: Box<CaptureRecord>,
    /// `record.storage_payload_json().len()`, counted by [`CaptureRecord::storage_payload_len`].
    pub len: usize,
}

#[derive(Debug, Clone)]
pub struct RecordWrite {
    pub id: String,
    pub started_at: f64,
    pub payload: String,
    /// Stored in place of `payload` (which is then empty) after the writer thread serializes it,
    /// so a write that a later save of the same record supersedes is never serialized.
    pub lazy_payload: Option<LazyPayload>,
    /// When set, the stored payload is `payload` with `"seq":N,` spliced in after its opening
    /// brace ([`Self::stored_payload`]), so a caller can number a serialized record without
    /// moving its (possibly megabytes long) JSON.
    pub payload_seq: Option<u64>,
    pub rewrite: bool,
    pub event_start: usize,
    pub events: Vec<String>,
    /// True only when the caller knows no SQLite row exists for `id` yet, so a delete that
    /// arrives before this write is committed has nothing to remove. Leave false when unsure.
    pub new_record: bool,
}

/// The `"seq":N,` text spliced into a record payload for [`RecordWrite::payload_seq`].
pub(crate) fn seq_prefix(seq: u64) -> String {
    format!("\"seq\":{seq},")
}

/// Payload buffers displaced when a newer save supersedes an unflushed queued save; dropped
/// after releasing `QueueState`'s lock so deallocating large records never extends lock hold time.
struct SupersededSave {
    _payload: String,
    _lazy_payload: Option<LazyPayload>,
    _events: Vec<String>,
}

impl RecordWrite {
    fn queued_bytes(&self) -> usize {
        self.lazy_payload
            .as_ref()
            .map_or(self.payload.len(), |lazy| lazy.len)
            + self.payload_seq.map_or(0, |seq| seq_prefix(seq).len())
            + self.events.iter().map(String::len).sum::<usize>()
    }

    /// The exact text stored in the `records` table for this write.
    pub fn stored_payload(&self) -> Result<std::borrow::Cow<'_, str>, CoreError> {
        let json: std::borrow::Cow<'_, str> = match &self.lazy_payload {
            Some(lazy) => {
                let json = lazy.record.storage_payload_json()?;
                debug_assert_eq!(json.len(), lazy.len, "counted payload length drifted");
                if json.len() != lazy.len {
                    tracing::error!(
                        counted = lazy.len,
                        actual = json.len(),
                        "Counted record payload length differs from the stored payload"
                    );
                }
                std::borrow::Cow::Owned(json)
            }
            None => std::borrow::Cow::Borrowed(self.payload.as_str()),
        };
        Ok(match self.payload_seq {
            Some(seq) if json.starts_with('{') => {
                let prefix = seq_prefix(seq);
                let mut out = String::with_capacity(json.len() + prefix.len());
                out.push('{');
                out.push_str(&prefix);
                out.push_str(&json[1..]);
                std::borrow::Cow::Owned(out)
            }
            _ => json,
        })
    }

    /// Fold a later write of the same record into this unflushed one. Returns `Ok(superseded)`
    /// holding any displaced payloads to drop outside the queue lock, or `Err(later)` when the
    /// event rows cannot be merged contiguously.
    fn absorb(&mut self, later: RecordWrite) -> Result<SupersededSave, RecordWrite> {
        let replaced_events = if later.rewrite {
            // A rewrite resets the event rows, so earlier unflushed events are irrelevant.
            self.rewrite = true;
            self.event_start = later.event_start;
            std::mem::replace(&mut self.events, later.events)
        } else {
            let end = self.event_start + self.events.len();
            if later.event_start < self.event_start || later.event_start > end {
                return Err(later);
            }
            let offset = later.event_start - self.event_start;
            let mut replaced = Vec::new();
            for (idx, event) in later.events.into_iter().enumerate() {
                match self.events.get_mut(offset + idx) {
                    Some(slot) => replaced.push(std::mem::replace(slot, event)),
                    None => self.events.push(event),
                }
            }
            replaced
        };
        self.started_at = later.started_at;
        let old_payload = std::mem::replace(&mut self.payload, later.payload);
        let old_lazy_payload = std::mem::replace(&mut self.lazy_payload, later.lazy_payload);
        self.payload_seq = later.payload_seq;
        Ok(SupersededSave {
            _payload: old_payload,
            _lazy_payload: old_lazy_payload,
            _events: replaced_events,
        })
    }
}

enum WriteOp {
    Save(RecordWrite),
    Delete(Vec<String>),
}

impl WriteOp {
    fn queued_bytes(&self) -> usize {
        match self {
            Self::Save(write) => write.queued_bytes(),
            Self::Delete(ids) => ids.iter().map(String::len).sum(),
        }
    }
}

#[derive(Default)]
struct QueueState {
    next_seq: u64,
    ops: BTreeMap<u64, WriteOp>,
    /// Sequence number of the newest unflushed [`WriteOp::Save`] per record id.
    latest_save: HashMap<String, u64>,
    /// Ids whose only unflushed write is a single queued [`WriteOp::Save`] of a record that has
    /// no SQLite row. Deleting such a record needs no SQL at all.
    unpersisted: HashSet<String>,
    queued_bytes: usize,
    /// Lowest sequence number of the batch the writer is committing right now.
    in_flight_min: Option<u64>,
    flush_waiters: usize,
    shutdown: bool,
}

impl QueueState {
    fn push_save(&mut self, write: RecordWrite) -> Option<SupersededSave> {
        let mut write = write;
        if let Some(&seq) = self.latest_save.get(&write.id)
            && let Some(WriteOp::Save(existing)) = self.ops.get_mut(&seq)
        {
            let before = existing.queued_bytes();
            let result = existing.absorb(write);
            let after = existing.queued_bytes();
            self.queued_bytes = self
                .queued_bytes
                .saturating_sub(before)
                .saturating_add(after);
            match result {
                Ok(superseded) => return Some(superseded),
                Err(back) => {
                    // Two saves of the record are now queued; a delete cannot just cancel one.
                    self.unpersisted.remove(&back.id);
                    write = back;
                }
            }
        } else if write.new_record {
            self.unpersisted.insert(write.id.clone());
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.queued_bytes = self.queued_bytes.saturating_add(write.queued_bytes());
        self.latest_save.insert(write.id.clone(), seq);
        self.ops.insert(seq, WriteOp::Save(write));
        None
    }

    fn push_delete(&mut self, ids: &[String]) -> Vec<WriteOp> {
        let mut cancelled_ops = Vec::new();
        if ids.is_empty() {
            return cancelled_ops;
        }
        let mut sql_ids: Vec<String> = Vec::with_capacity(ids.len());
        for id in ids {
            // The delete supersedes any unflushed upsert of the record.
            let mut cancelled = false;
            if let Some(seq) = self.latest_save.remove(id)
                && let Some(op) = self.ops.remove(&seq)
            {
                self.queued_bytes = self.queued_bytes.saturating_sub(op.queued_bytes());
                cancelled_ops.push(op);
                cancelled = true;
            }
            // A record that never reached SQLite has nothing to delete once its save is gone.
            if self.unpersisted.remove(id) && cancelled {
                continue;
            }
            sql_ids.push(id.clone());
        }
        if sql_ids.is_empty() {
            return cancelled_ops;
        }
        let added: usize = sql_ids.iter().map(String::len).sum();
        self.queued_bytes = self.queued_bytes.saturating_add(added);
        if let Some(mut last) = self.ops.last_entry()
            && let WriteOp::Delete(existing) = last.get_mut()
        {
            existing.append(&mut sql_ids);
            return cancelled_ops;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.ops.insert(seq, WriteOp::Delete(sql_ids));
        cancelled_ops
    }

    fn flushed_before(&self, target: u64) -> bool {
        self.ops.keys().next().is_none_or(|&seq| seq >= target)
            && self.in_flight_min.is_none_or(|seq| seq >= target)
    }
}

/// State shared between a [`Storage`] and its background writer thread.
struct WriterShared {
    conn: Arc<Mutex<Connection>>,
    queue: Mutex<QueueState>,
    /// Wakes the writer (new work, flush request, shutdown).
    work: Condvar,
    /// Wakes flushers and blocked enqueuers (a batch finished or left the queue).
    progress: Condvar,
    errors: AtomicU64,
    last_error: Mutex<Option<String>>,
}

impl WriterShared {
    fn record_error(&self, err: &rusqlite::Error) {
        tracing::error!(error = %err, "streamglass: background capture write failed");
        self.errors.fetch_add(1, Ordering::Relaxed);
        *self.last_error.lock() = Some(err.to_string());
    }

    fn enqueue(&self, write: Option<RecordWrite>, delete_ids: &[String]) {
        let mut queue = self.queue.lock();
        while queue.queued_bytes > WRITE_QUEUE_MAX_BYTES && !queue.shutdown {
            self.progress.wait(&mut queue);
        }
        let superseded = write.and_then(|write| queue.push_save(write));
        let cancelled = queue.push_delete(delete_ids);
        drop(queue);
        self.work.notify_one();
        drop((superseded, cancelled));
    }

    /// Block until the queue is below the soft limit. Callers use this before taking the engine
    /// lock so that a slow disk stalls only the writer's callers, not every reader of the state.
    fn wait_for_capacity(&self) {
        let mut queue = self.queue.lock();
        while queue.queued_bytes > WRITE_QUEUE_SOFT_BYTES && !queue.shutdown {
            self.progress.wait(&mut queue);
        }
    }

    fn flush(&self) {
        let mut queue = self.queue.lock();
        let target = queue.next_seq;
        if queue.flushed_before(target) {
            return;
        }
        queue.flush_waiters += 1;
        self.work.notify_all();
        while !queue.flushed_before(target) {
            self.progress.wait(&mut queue);
        }
        queue.flush_waiters -= 1;
    }

    fn run(&self) {
        loop {
            let batch: Vec<WriteOp> = {
                let mut queue = self.queue.lock();
                while queue.ops.is_empty() {
                    if queue.shutdown {
                        return;
                    }
                    self.work.wait(&mut queue);
                }
                let deadline = Instant::now() + WRITE_BATCH_LINGER;
                while queue.flush_waiters == 0
                    && !queue.shutdown
                    && queue.ops.len() < WRITE_BATCH_MAX_OPS
                    && !self.work.wait_until(&mut queue, deadline).timed_out()
                {}
                let mut batch = Vec::with_capacity(queue.ops.len().min(WRITE_BATCH_MAX_OPS));
                let mut first = None;
                while batch.len() < WRITE_BATCH_MAX_OPS
                    && let Some((seq, op)) = queue.ops.pop_first()
                {
                    first.get_or_insert(seq);
                    if let WriteOp::Save(write) = &op {
                        if queue.latest_save.get(&write.id) == Some(&seq) {
                            queue.latest_save.remove(&write.id);
                        }
                        // Committing now: the record will have a row.
                        queue.unpersisted.remove(&write.id);
                    }
                    queue.queued_bytes = queue.queued_bytes.saturating_sub(op.queued_bytes());
                    batch.push(op);
                }
                queue.in_flight_min = first;
                self.progress.notify_all();
                batch
            };

            self.commit(&batch);

            let mut queue = self.queue.lock();
            queue.in_flight_min = None;
            drop(queue);
            self.progress.notify_all();
        }
    }

    /// Commit everything queued on the calling thread (used only if no writer thread exists).
    fn drain_inline(&self) {
        let batch: Vec<WriteOp> = {
            let mut queue = self.queue.lock();
            queue.latest_save.clear();
            queue.unpersisted.clear();
            queue.queued_bytes = 0;
            std::mem::take(&mut queue.ops).into_values().collect()
        };
        if !batch.is_empty() {
            self.commit(&batch);
        }
        self.progress.notify_all();
    }

    fn commit(&self, batch: &[WriteOp]) {
        let mut conn = self.conn.lock();
        if let Err(err) = Self::commit_ops(&mut conn, batch) {
            if batch.len() > 1 {
                // Isolate the failing operation so one bad write cannot drop its neighbours.
                self.record_error(&err);
                for op in batch {
                    if let Err(err) = Self::commit_ops(&mut conn, std::slice::from_ref(op)) {
                        self.record_error(&err);
                    }
                }
            } else {
                self.record_error(&err);
            }
        }
    }

    fn commit_ops(conn: &mut Connection, ops: &[WriteOp]) -> Result<(), rusqlite::Error> {
        let tx = conn.transaction()?;
        // Deletes are gathered and issued as a few multi-row statements. A delete only has to
        // run before a later save of the same id, so a save of any other id does not break the
        // run, and a save of a pending id flushes it first.
        let mut pending: Vec<&str> = Vec::new();
        let mut pending_set: HashSet<&str> = HashSet::new();
        for op in ops {
            match op {
                WriteOp::Save(write) => {
                    if pending_set.contains(write.id.as_str()) {
                        Self::delete_ids(&tx, &pending)?;
                        pending.clear();
                        pending_set.clear();
                    }
                    let payload = write
                        .stored_payload()
                        .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
                    tx.prepare_cached("INSERT OR REPLACE INTO records VALUES (?1, ?2, ?3)")?
                        .execute(params![write.id, write.started_at, &*payload])?;
                    if write.rewrite {
                        tx.prepare_cached("DELETE FROM events WHERE record=?1")?
                            .execute(params![write.id])?;
                    }
                    if !write.events.is_empty() {
                        let mut stmt =
                            tx.prepare_cached("INSERT OR REPLACE INTO events VALUES (?1, ?2, ?3)")?;
                        for (idx, item) in write.events.iter().enumerate() {
                            let seq = (write.event_start + idx) as i64;
                            stmt.execute(params![write.id, seq, item])?;
                        }
                    }
                }
                WriteOp::Delete(ids) => {
                    for id in ids {
                        if pending_set.insert(id.as_str()) {
                            pending.push(id.as_str());
                        }
                    }
                }
            }
        }
        Self::delete_ids(&tx, &pending)?;
        tx.commit()
    }

    /// Delete `ids` from `records` and `events` with chunked `IN (...)` statements.
    fn delete_ids(tx: &rusqlite::Transaction<'_>, ids: &[&str]) -> Result<(), rusqlite::Error> {
        for chunk in ids.chunks(DELETE_CHUNK) {
            for sql in [
                "DELETE FROM records WHERE id IN ",
                "DELETE FROM events WHERE record IN ",
            ] {
                let mut full = String::with_capacity(sql.len() + chunk.len() * 2 + 2);
                full.push_str(sql);
                full.push('(');
                for n in 0..chunk.len() {
                    if n > 0 {
                        full.push(',');
                    }
                    full.push('?');
                }
                full.push(')');
                if chunk.len() == DELETE_CHUNK {
                    tx.prepare_cached(&full)?
                        .execute(rusqlite::params_from_iter(chunk.iter()))?;
                } else {
                    tx.prepare(&full)?
                        .execute(rusqlite::params_from_iter(chunk.iter()))?;
                }
            }
        }
        Ok(())
    }
}

/// Cloneable handle to the write queue's backpressure. [`Self::wait_for_capacity`] returns at
/// once unless a lot of unwritten data is queued (a stalled disk), so callers can call it
/// before every save, outside any lock.
#[derive(Clone)]
pub struct WriteBackpressure(Arc<WriterShared>);

impl WriteBackpressure {
    /// Block while the queue holds more than half of its memory budget.
    pub fn wait_for_capacity(&self) {
        self.0.wait_for_capacity();
    }
}

impl Debug for WriteBackpressure {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("WriteBackpressure")
    }
}

/// SQLite WAL database handle owning `captures.sqlite3`.
///
/// Capture record upserts, event appends and eviction deletes are queued and committed in
/// batches by a background writer thread, so callers never wait on SQLite for them. Every other
/// method flushes the queue first, which keeps operations ordered.
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
    shared: Arc<WriterShared>,
    writer: Mutex<Option<JoinHandle<()>>>,
    db_path: PathBuf,
    bodies_dir: PathBuf,
    ephemeral_bodies_dir: bool,
}

impl Debug for Storage {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.debug_struct("Storage")
            .field("db_path", &self.db_path)
            .field("bodies_dir", &self.bodies_dir)
            .finish()
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        self.flush();
        self.shared.queue.lock().shutdown = true;
        self.shared.work.notify_all();
        self.shared.progress.notify_all();
        if let Some(handle) = self.writer.lock().take() {
            let _ = handle.join();
        }
        if self.ephemeral_bodies_dir {
            let _ = std::fs::remove_dir_all(&self.bodies_dir);
        }
    }
}

impl Storage {
    fn from_connection(
        conn: Connection,
        db_path: PathBuf,
        bodies_dir: PathBuf,
        ephemeral_bodies_dir: bool,
    ) -> Self {
        let conn = Arc::new(Mutex::new(conn));
        let shared = Arc::new(WriterShared {
            conn: Arc::clone(&conn),
            queue: Mutex::new(QueueState::default()),
            work: Condvar::new(),
            progress: Condvar::new(),
            errors: AtomicU64::new(0),
            last_error: Mutex::new(None),
        });
        Self {
            conn,
            shared,
            writer: Mutex::new(None),
            db_path,
            bodies_dir,
            ephemeral_bodies_dir,
        }
    }

    /// Open or initialize `{data_dir}/captures.sqlite3` with WAL mode and 0700 permissions.
    pub fn open(data_dir: &Path) -> Result<Self, CoreError> {
        std::fs::create_dir_all(data_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700));
        }

        let db_path = data_dir.join("captures.sqlite3");
        let bodies_dir = data_dir.join(BODIES_SUBDIR);
        let conn = Connection::open(&db_path)?;
        Self::init_conn(&conn)?;
        Ok(Self::from_connection(conn, db_path, bodies_dir, false))
    }

    /// Open an in-memory SQLite database (useful for isolated unit tests).
    pub fn open_in_memory() -> Result<Self, CoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(&conn)?;
        let bodies_dir = std::env::temp_dir().join(format!(
            "streamglass-mem-bodies-{}",
            Uuid::new_v4().simple()
        ));
        Ok(Self::from_connection(
            conn,
            PathBuf::from(":memory:"),
            bodies_dir,
            true,
        ))
    }

    /// Directory under the data dir where spilled bodies and SSE event logs live.
    #[must_use]
    pub fn bodies_dir(&self) -> &Path {
        &self.bodies_dir
    }

    fn init_conn(conn: &Connection) -> Result<(), CoreError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA wal_autocheckpoint=4000;
            PRAGMA temp_store=MEMORY;
            PRAGMA cache_size=-8192;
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
        conn.busy_timeout(Duration::from_secs(5))?;
        let bodies_dir = db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(BODIES_SUBDIR);
        Ok(Some(Self::from_connection(
            conn,
            db_path.to_owned(),
            bodies_dir,
            false,
        )))
    }

    /// Flush queued capture writes, then lock the connection for testing/diagnostics.
    ///
    /// The guard excludes the background writer, so drop it before calling other `Storage`
    /// methods (they lock the same connection).
    #[must_use]
    pub fn connection(&self) -> MutexGuard<'_, Connection> {
        self.db()
    }

    /// Block until every capture write queued so far is committed to SQLite.
    pub fn flush(&self) {
        self.shared.flush();
    }

    /// Number of background write batches that failed (each failure was logged).
    #[must_use]
    pub fn write_error_count(&self) -> u64 {
        self.shared.errors.load(Ordering::Relaxed)
    }

    /// Message of the most recent background write failure, if any.
    #[must_use]
    pub fn last_write_error(&self) -> Option<String> {
        self.shared.last_error.lock().clone()
    }

    /// Flush queued writes and lock the connection.
    fn db(&self) -> MutexGuard<'_, Connection> {
        self.flush();
        self.conn.lock()
    }

    /// Handle for waiting out a backed-up write queue without holding the engine lock.
    #[must_use]
    pub fn backpressure(&self) -> WriteBackpressure {
        WriteBackpressure(Arc::clone(&self.shared))
    }

    /// Queue `write` and delete `evict_ids` (applied after it), returning without SQLite I/O.
    /// The writer commits them in order with neighbouring queued operations.
    pub fn enqueue_record_write(&self, write: RecordWrite, evict_ids: &[String]) {
        self.shared.enqueue(Some(write), evict_ids);
        self.ensure_writer();
        for id in evict_ids {
            remove_spill_files_for_id(&self.bodies_dir, id);
        }
    }

    /// Queue deletion of live capture records and their event rows without SQLite I/O.
    pub fn enqueue_delete_records(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        self.shared.enqueue(None, ids);
        self.ensure_writer();
        for id in ids {
            remove_spill_files_for_id(&self.bodies_dir, id);
        }
    }

    /// Start the writer thread on first use; without one, commit queued work inline.
    fn ensure_writer(&self) {
        let mut writer = self.writer.lock();
        if writer.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        match std::thread::Builder::new()
            .name("streamglass-storage-writer".to_string())
            .spawn(move || shared.run())
        {
            Ok(handle) => *writer = Some(handle),
            Err(err) => {
                tracing::error!(error = %err, "streamglass: cannot start capture writer thread");
                self.shared.drain_inline();
            }
        }
    }

    /// Load all 9 config keys from `config`, applying defaults and legacy migrations
    /// (`service.py:236-262`).
    pub fn load_config(
        &self,
        default_proxy_port: Option<u16>,
    ) -> Result<PersistedConfig, CoreError> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT key, value FROM config")?;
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
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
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
        let conn = self.db();
        let mut records_vec: Vec<CaptureRecord> = Vec::new();
        let mut record_ids = HashSet::new();
        {
            let mut stmt = conn.prepare("SELECT id, payload FROM records ORDER BY started DESC")?;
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
            let mut stmt = conn.prepare("SELECT id, length(CAST(payload AS BLOB)) FROM records")?;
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
            let mut stmt = conn.prepare(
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
            let mut stmt =
                conn.prepare("SELECT payload FROM events WHERE record=?1 ORDER BY seq")?;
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
                conn.execute(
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

    /// Validate and queue a capture record, appending new SSE event rows (or rewriting them on
    /// shrink) and deleting any evicted record IDs in the same background transaction
    /// (`service.py:333-374`). Returns `(payload_size, event_count, event_bytes)`.
    ///
    /// Only validation and serialization errors are returned; SQLite failures are logged by the
    /// writer and counted in [`Self::write_error_count`].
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

        self.enqueue_record_write(
            RecordWrite {
                id: record.id.clone(),
                started_at: record.started_at,
                payload,
                lazy_payload: None,
                payload_seq: None,
                rewrite,
                event_start: start_idx,
                events: serialized_new_events,
                new_record: false,
            },
            evict_ids,
        );
        Ok((payload_size, record.events.len(), event_bytes))
    }

    /// Delete specific live capture records and their event rows in one transaction.
    pub fn delete_records(&mut self, ids: &[String]) -> Result<(), CoreError> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.db();
        Self::delete_records_conn(&mut conn, ids)?;
        drop(conn);
        for id in ids {
            remove_spill_files_for_id(&self.bodies_dir, id);
        }
        Ok(())
    }

    fn delete_records_conn(conn: &mut Connection, ids: &[String]) -> Result<(), CoreError> {
        let tx = conn.transaction()?;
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
        let mut conn = self.db();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM records", [])?;
        tx.execute("DELETE FROM events", [])?;
        tx.commit()?;
        conn.execute_batch("VACUUM;")?;
        drop(conn);
        self.clear_live_spill_files();
        Ok(())
    }

    /// Remove every top-level file under `<data_dir>/bodies/` while preserving `sessions/`.
    fn clear_live_spill_files(&self) {
        if let Ok(entries) = std::fs::read_dir(&self.bodies_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }

    /// Remove orphan spill files not referenced by any live record or saved session.
    pub fn cleanup_orphan_spill_files(&self) -> usize {
        let conn = self.db();
        let mut live_files = HashSet::new();
        if let Ok(mut stmt) = conn.prepare("SELECT payload FROM records")
            && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0))
        {
            for payload in rows.flatten() {
                if let Ok(val) = serde_json::from_str::<Value>(&payload) {
                    for side in ["request", "response"] {
                        if let Some(file) = val
                            .get(side)
                            .and_then(|m| m.get("bodyFile"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty() && !s.starts_with("sessions/"))
                        {
                            live_files.insert(file.to_string());
                        }
                    }
                    if let Some(file) = val
                        .get("eventsFile")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty() && !s.starts_with("sessions/"))
                    {
                        live_files.insert(file.to_string());
                    }
                }
            }
        }
        let mut live_sessions = HashSet::new();
        if let Ok(mut stmt) = conn.prepare("SELECT id FROM capture_sessions")
            && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0))
        {
            for id in rows.flatten() {
                live_sessions.insert(sanitize_id_component(&id));
            }
        }
        drop(conn);
        body_store::cleanup_orphan_spill_files(&self.bodies_dir, &live_files, &live_sessions)
    }

    /// Clear unpinned live captures on startup while preserving pinned records and named archives.
    pub fn clear_unpinned_captures(&mut self) -> Result<usize, CoreError> {
        let mut conn = self.db();
        let mut to_delete = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT id, payload FROM records")?;
            let rows = stmt.query_map([], |row| {
                let id: String = row.get(0)?;
                let payload: String = row.get(1)?;
                Ok((id, payload))
            })?;
            for row in rows {
                let (id, payload) = row?;
                // Pinned and saved captures are both kept.
                let kept = serde_json::from_str::<Value>(&payload)
                    .ok()
                    .is_some_and(|v| {
                        ["pinned", "saved"]
                            .iter()
                            .any(|key| v.get(*key).and_then(Value::as_bool).unwrap_or(false))
                    });
                if !kept {
                    to_delete.push(id);
                }
            }
        }
        let deleted = to_delete.len();
        if deleted > 0 {
            Self::delete_records_conn(&mut conn, &to_delete)?;
            conn.execute_batch("VACUUM;")?;
        }
        drop(conn);
        for id in &to_delete {
            remove_spill_files_for_id(&self.bodies_dir, id);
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
        let removed = if keep_captures {
            0
        } else if preserve_pinned {
            self.clear_unpinned_captures()?
        } else {
            self.discard_captures()?;
            0
        };
        let _ = self.cleanup_orphan_spill_files();
        Ok(removed)
    }

    /// Shutdown live-capture cleanup (`__main__.py:63-67`).
    pub fn shutdown_cleanup(&mut self, keep_captures: bool) -> Result<(), CoreError> {
        if !keep_captures {
            self.discard_captures()?;
        }
        self.db()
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

        let session_id = Uuid::new_v4().to_string();
        let created = now_epoch_secs();
        let mut copied_any_spill = false;

        let mut payloads = Vec::with_capacity(sorted.len());
        let mut total_size = 0usize;
        let build_result: Result<(), CoreError> = (|| {
            for rec in &sorted {
                let mut exported = rec.exported();
                if let Some(req) = exported.request.as_mut()
                    && let Some(rel) = req.body_file.clone().filter(|s| !s.is_empty())
                {
                    let copied = copy_spill_for_session(&self.bodies_dir, &session_id, &rel)?;
                    req.body_file = Some(copied);
                    copied_any_spill = true;
                }
                if let Some(resp) = exported.response.as_mut()
                    && let Some(rel) = resp.body_file.clone().filter(|s| !s.is_empty())
                {
                    let copied = copy_spill_for_session(&self.bodies_dir, &session_id, &rel)?;
                    resp.body_file = Some(copied);
                    copied_any_spill = true;
                }
                if let Some(rel) = exported.events_file.clone().filter(|s| !s.is_empty()) {
                    let copied = copy_spill_for_session(&self.bodies_dir, &session_id, &rel)?;
                    exported.events_file = Some(copied);
                    copied_any_spill = true;
                }
                let json = serde_json::to_string(&exported)?;
                total_size += json.len();
                payloads.push((rec.id.as_str(), json));
            }
            Ok(())
        })();
        if let Err(err) = build_result {
            if copied_any_spill {
                remove_session_spill_dir(&self.bodies_dir, &session_id);
            }
            return Err(err);
        }

        let count = payloads.len();

        let commit_res: Result<CaptureSessionMeta, CoreError> = (|| {
            let mut conn = self.db();
            let tx = conn.transaction()?;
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
            Self::session_meta_conn(&conn, &session_id)
        })();
        if commit_res.is_err() && copied_any_spill {
            remove_session_spill_dir(&self.bodies_dir, &session_id);
        }
        commit_res
    }

    /// Fetch metadata for a saved session archive by ID.
    pub fn get_session_meta(&self, session_id: &str) -> Result<CaptureSessionMeta, CoreError> {
        Self::session_meta_conn(&self.db(), session_id)
    }

    fn session_meta_conn(
        conn: &Connection,
        session_id: &str,
    ) -> Result<CaptureSessionMeta, CoreError> {
        let row = conn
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
        let conn = self.db();
        let mut stmt = conn.prepare(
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
        let conn = self.db();
        let meta = Self::session_meta_conn(&conn, session_id)?;
        let mut stmt =
            conn.prepare("SELECT payload FROM session_records WHERE session=?1 ORDER BY ordinal")?;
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
        let conn = self.db();
        let _ = Self::session_meta_conn(&conn, session_id)?;
        let payload: Option<String> = conn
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
        let conn = self.db();
        let updated = conn.execute(
            "UPDATE capture_sessions SET name=?1 WHERE id=?2",
            params![clean_name, session_id],
        )?;
        if updated == 0 {
            return Err(CoreError::NotFound("Saved session not found".to_string()));
        }
        Self::session_meta_conn(&conn, session_id)
    }

    /// Delete a saved session and its records atomically (`capture_sessions.py:143-149`).
    pub fn delete_session(&mut self, session_id: &str) -> Result<(), CoreError> {
        let mut conn = self.db();
        let _ = Self::session_meta_conn(&conn, session_id)?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM session_records WHERE session=?1",
            params![session_id],
        )?;
        tx.execute(
            "DELETE FROM capture_sessions WHERE id=?1",
            params![session_id],
        )?;
        tx.commit()?;
        drop(conn);
        remove_session_spill_dir(&self.bodies_dir, session_id);
        Ok(())
    }

    /// Write a v2 NDJSON archive stream from one database snapshot and return its metadata.
    pub fn write_session_v2_ndjson(
        &self,
        session_id: &str,
        writer: &mut dyn Write,
    ) -> Result<CaptureSessionMeta, CoreError> {
        let conn = self.db();
        let snapshot = conn.unchecked_transaction()?;
        let meta = Self::session_meta_conn(&conn, session_id)?;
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
        let mut conn = self.db();
        let tx = conn.transaction()?;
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

        Self::session_meta_conn(&conn, &session_id)
    }

    /// Write version-1 export-all JSON matching `GET /api/export-all` (`api.py:523-542`).
    pub fn write_export_all_v1_json(
        &self,
        records: &[&CaptureRecord],
        writer: &mut dyn Write,
    ) -> Result<(), CoreError> {
        write_export_all_v1_json_with_bodies(records, Some(&self.bodies_dir), writer)
    }
}

/// Write version-1 export-all JSON without needing the storage handle, so callers can snapshot
/// records under the engine lock and serialize after releasing it.
pub fn write_export_all_v1_json(
    records: &[&CaptureRecord],
    writer: &mut dyn Write,
) -> Result<(), CoreError> {
    write_export_all_v1_json_with_bodies(records, None, writer)
}

/// Write version-1 export-all JSON, optionally hydrating disk-spilled bodies and SSE events from
/// `bodies_dir` so exported sessions include full bodies and events.
pub fn write_export_all_v1_json_with_bodies(
    records: &[&CaptureRecord],
    bodies_dir: Option<&Path>,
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
        let mut exported = rec.exported();
        if let Some(dir) = bodies_dir {
            if let Some(req) = exported.request.as_mut()
                && req.has_stored_body()
                && hydrate_message_from_disk(Some(dir), req, true).is_ok()
            {
                req.body_file = None;
                req.body_stored = None;
            }
            if let Some(resp) = exported.response.as_mut()
                && resp.has_stored_body()
                && hydrate_message_from_disk(Some(dir), resp, true).is_ok()
            {
                resp.body_file = None;
                resp.body_stored = None;
            }
            if let Some(rel) = exported.events_file.clone().filter(|s| !s.is_empty())
                && let Ok(extra) = load_spilled_events(dir, &rel)
            {
                exported
                    .events
                    .extend(extra.iter().map(SseEvent::to_wire_event));
                exported.events_file = None;
                exported.spilled_event_count = None;
            }
        }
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
        "saved",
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

    // Never allow an imported archive record to reference arbitrary local spill files.
    for source in ["request", "response"] {
        if let Some(msg) = obj.get_mut(source).and_then(Value::as_object_mut) {
            let had_stored = msg.remove("bodyStored").and_then(|v| v.as_bool()) == Some(true);
            let had_file = msg.remove("bodyFile").is_some();
            if (had_stored || had_file)
                && msg
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
                && msg
                    .get("bodyBase64")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .is_empty()
            {
                msg.insert("bodyUnavailable".to_string(), Value::Bool(true));
            }
        }
    }
    obj.remove("eventsFile");
    obj.remove("spilledEventCount");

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

#[cfg(test)]
mod write_queue_tests {
    use super::*;

    fn write(id: &str, new_record: bool) -> RecordWrite {
        RecordWrite {
            id: id.to_string(),
            started_at: 1.0,
            payload: format!("payload-{id}"),
            lazy_payload: None,
            payload_seq: None,
            rewrite: false,
            event_start: 0,
            events: Vec::new(),
            new_record,
        }
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    fn delete_count(queue: &QueueState) -> usize {
        queue
            .ops
            .values()
            .map(|op| match op {
                WriteOp::Delete(ids) => ids.len(),
                WriteOp::Save(_) => 0,
            })
            .sum()
    }

    #[test]
    fn delete_of_an_unflushed_new_record_is_dropped_entirely() {
        let mut queue = QueueState::default();
        queue.push_save(write("a", true));
        queue.push_delete(&ids(&["a"]));
        assert!(queue.ops.is_empty());
        assert_eq!(queue.queued_bytes, 0);
        assert!(queue.latest_save.is_empty() && queue.unpersisted.is_empty());
    }

    #[test]
    fn new_record_updates_before_the_delete_still_drop_it() {
        let mut queue = QueueState::default();
        queue.push_save(write("a", true));
        // A later update of the same record is absorbed into the queued save.
        queue.push_save(write("a", false));
        assert_eq!(queue.ops.len(), 1);
        queue.push_delete(&ids(&["a"]));
        assert!(queue.ops.is_empty());
        assert_eq!(queue.queued_bytes, 0);
    }

    #[test]
    fn delete_is_kept_when_the_record_may_already_be_stored() {
        // Caller did not vouch that the record is new (loaded from SQLite, imported, unsure).
        let mut queue = QueueState::default();
        queue.push_save(write("a", false));
        queue.push_delete(&ids(&["a"]));
        assert_eq!(delete_count(&queue), 1);
        assert!(!queue.ops.values().any(|op| matches!(op, WriteOp::Save(_))));

        // No queued save at all: the row can only be in SQLite.
        let mut queue = QueueState::default();
        queue.push_delete(&ids(&["b"]));
        assert_eq!(delete_count(&queue), 1);
    }

    #[test]
    fn delete_is_kept_once_the_save_left_the_queue() {
        let mut queue = QueueState::default();
        queue.push_save(write("a", true));
        // The writer popped the save into a batch (it is being committed).
        let (seq, _) = queue.ops.pop_first().expect("save");
        queue.latest_save.remove("a");
        queue.unpersisted.remove("a");
        let _ = seq;
        queue.push_delete(&ids(&["a"]));
        assert_eq!(delete_count(&queue), 1);
    }

    #[test]
    fn two_queued_saves_of_a_new_record_keep_the_delete() {
        let mut queue = QueueState::default();
        queue.push_save(write("a", true));
        // A rewrite that cannot be merged contiguously forces a second queued save.
        let mut gap = write("a", false);
        gap.event_start = 5;
        gap.events = vec!["e".to_string()];
        queue.push_save(gap);
        assert_eq!(queue.ops.len(), 2);
        queue.push_delete(&ids(&["a"]));
        assert_eq!(delete_count(&queue), 1, "the older save is still queued");
    }

    #[test]
    fn mixed_delete_keeps_only_ids_that_may_be_stored() {
        let mut queue = QueueState::default();
        queue.push_save(write("fresh", true));
        queue.push_delete(&ids(&["fresh", "old"]));
        assert_eq!(delete_count(&queue), 1);
        match queue.ops.values().next() {
            Some(WriteOp::Delete(list)) => assert_eq!(list, &ids(&["old"])),
            _ => panic!("expected the delete of the stored record"),
        }
    }

    fn stored(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT id FROM records ORDER BY id")
            .expect("prepare");
        stmt.query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .map(|r| r.expect("row"))
            .collect()
    }

    fn events_of(conn: &Connection, id: &str) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM events WHERE record=?1", [id], |r| {
            r.get(0)
        })
        .expect("count")
    }

    #[test]
    fn batched_deletes_coalesce_but_stay_ordered_against_saves_of_the_same_id() {
        let storage = Storage::open_in_memory().expect("open");
        let mut conn = storage.conn.lock();
        let with_event = |id: &str| {
            let mut w = write(id, false);
            w.events = vec!["ev".to_string()];
            WriteOp::Save(w)
        };
        // Seed rows 0..450 so the delete spans several chunks.
        let seed: Vec<WriteOp> = (0..450).map(|n| with_event(&format!("r{n:03}"))).collect();
        WriterShared::commit_ops(&mut conn, &seed).expect("seed");
        assert_eq!(stored(&conn).len(), 450);

        // Alternating save/delete as the proxy produces under eviction, plus a delete of an id
        // that is saved again afterwards (the save must survive) and the reverse order.
        let mut ops: Vec<WriteOp> = Vec::new();
        for n in 0..450 {
            ops.push(WriteOp::Save(write(&format!("n{n:03}"), true)));
            ops.push(WriteOp::Delete(vec![format!("r{n:03}")]));
        }
        ops.push(WriteOp::Delete(vec!["n010".to_string()])); // delete after its save
        ops.push(WriteOp::Save(write("n010", false))); // save after the delete
        ops.push(WriteOp::Save(write("n020", false)));
        ops.push(WriteOp::Delete(vec!["n020".to_string()])); // save then delete
        WriterShared::commit_ops(&mut conn, &ops).expect("batch");

        let rows = stored(&conn);
        assert!(
            !rows.iter().any(|id| id.starts_with('r')),
            "old rows deleted"
        );
        assert!(
            rows.contains(&"n010".to_string()),
            "save after delete survives"
        );
        assert!(
            !rows.contains(&"n020".to_string()),
            "delete after save wins"
        );
        assert_eq!(rows.len(), 450 - 1);
        let leftover_events: i64 = conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
            .expect("count");
        assert_eq!(
            leftover_events, 0,
            "event rows of deleted records are removed"
        );
        assert_eq!(events_of(&conn, "r000"), 0);
    }
}
