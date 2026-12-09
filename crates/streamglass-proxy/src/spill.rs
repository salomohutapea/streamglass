//! Non-blocking disk spill writers for large HTTP bodies (> 8 MiB) and spilled SSE events.
//!
//! Forwarding tasks push raw wire chunks synchronously via [`BodySpillWriter::push`] using a
//! bounded [`tokio::sync::mpsc`] channel backed by a strict-FIFO overflow queue. Forwarding never
//! `.await`s disk I/O and never drops chunks silently. A dedicated `spawn_blocking` task writes
//! sequential chunks through a 256 KiB `BufWriter`, handles disk errors cleanly (removing any
//! partial file and surfacing an explicit warning), and probes the completed file for its bounded
//! 64 KiB preview and decoded byte length.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use streamglass_core::{
    BodySide, HttpMessage, LARGE_BODY_PREVIEW_LIMIT, SPILL_WRITE_FAILED_WARNING_PREFIX, SpillProbe,
    SseEvent, StreamPreviewAccumulator, ensure_bodies_dir, message_content_encoding,
    probe_spill_file, resolve_spill_path, restrict_file_permissions, spill_body_filename,
    spill_events_filename,
};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::JoinHandle;

/// Bounded fast-path channel depth for raw body chunks.
const BODY_CHANNEL_CAPACITY: usize = 128;
/// Bounded fast-path channel depth for serialized SSE event lines.
const EVENT_CHANNEL_CAPACITY: usize = 256;
/// Sequential disk write buffer size.
const DISK_BUF_CAPACITY: usize = 256 * 1024;

/// Completed metadata produced by [`BodySpillWriter::finish`].
#[derive(Debug, Clone)]
pub struct BodySpillFinished {
    pub file_name: String,
    pub total_wire_bytes: u64,
    pub probe: SpillProbe,
}

impl BodySpillFinished {
    /// Build an [`HttpMessage`] referencing the spilled raw body file plus its 64 KiB preview.
    #[must_use]
    pub fn into_http_message(
        self,
        headers: Vec<(String, String)>,
        request_meta: Option<(String, String)>,
        status_code: Option<u16>,
    ) -> HttpMessage {
        let (url, method) = match request_meta {
            Some((u, m)) => (Some(u), Some(m)),
            None => (None, None),
        };
        HttpMessage {
            headers,
            body: String::new(),
            body_base64: String::new(),
            url,
            method,
            status_code,
            size: self.probe.decoded_size,
            encoded_size: Some(self.total_wire_bytes),
            body_unavailable: None,
            body_unavailable_reason: None,
            body_stored: Some(true),
            body_file: Some(self.file_name),
            body_bytes: Some(self.total_wire_bytes),
            body_preview: Some(self.probe.preview_text),
            body_preview_bytes: Some(self.probe.preview_bytes),
            body_preview_encoding: Some(self.probe.preview_encoding),
            ..Default::default()
        }
    }
}

/// Non-blocking per-flow spill writer for a request or response body.
pub struct BodySpillWriter {
    tx: Option<mpsc::Sender<Bytes>>,
    overflow: VecDeque<Bytes>,
    failed: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    writer_closed: bool,
    fallback_preview: StreamPreviewAccumulator,
    handle: Option<JoinHandle<Result<BodySpillFinished, String>>>,
}

impl BodySpillWriter {
    /// Start writing raw wire bytes for `(flow_id, side)` to `<bodies_dir>/<flow_id>.<req|resp>`.
    pub fn start(
        bodies_dir: PathBuf,
        flow_id: &str,
        side: BodySide,
        headers: &[(String, String)],
    ) -> Self {
        let file_name = spill_body_filename(flow_id, side);
        let content_encoding = message_content_encoding(headers);
        let (tx, mut rx) = mpsc::channel::<Bytes>(BODY_CHANNEL_CAPACITY);
        let failed = Arc::new(AtomicBool::new(false));
        let aborted = Arc::new(AtomicBool::new(false));
        let failed_bg = Arc::clone(&failed);
        let aborted_bg = Arc::clone(&aborted);

        let handle = tokio::task::spawn_blocking(move || -> Result<BodySpillFinished, String> {
            let path = resolve_spill_path(&bodies_dir, &file_name).map_err(|e| e.to_string())?;
            if let Err(err) = ensure_bodies_dir(&bodies_dir) {
                failed_bg.store(true, Ordering::Release);
                return Err(err.to_string());
            }
            let file = match File::create(&path) {
                Ok(f) => f,
                Err(err) => {
                    failed_bg.store(true, Ordering::Release);
                    return Err(err.to_string());
                }
            };
            restrict_file_permissions(&path);
            let mut writer = BufWriter::with_capacity(DISK_BUF_CAPACITY, file);
            let mut total_wire_bytes = 0u64;

            while let Some(chunk) = rx.blocking_recv() {
                if aborted_bg.load(Ordering::Acquire) {
                    drop(writer);
                    let _ = fs::remove_file(&path);
                    return Err("Spill aborted".to_string());
                }
                if let Err(err) = writer.write_all(&chunk) {
                    failed_bg.store(true, Ordering::Release);
                    drop(writer);
                    let _ = fs::remove_file(&path);
                    return Err(err.to_string());
                }
                total_wire_bytes = total_wire_bytes.saturating_add(chunk.len() as u64);
            }

            if aborted_bg.load(Ordering::Acquire) {
                drop(writer);
                let _ = fs::remove_file(&path);
                return Err("Spill aborted".to_string());
            }

            if let Err(err) = writer.flush() {
                failed_bg.store(true, Ordering::Release);
                drop(writer);
                let _ = fs::remove_file(&path);
                return Err(err.to_string());
            }
            drop(writer);

            let probe = probe_spill_file(&path, &content_encoding, LARGE_BODY_PREVIEW_LIMIT)
                .map_err(|e| e.to_string())?;
            Ok(BodySpillFinished {
                file_name,
                total_wire_bytes,
                probe,
            })
        });

        Self {
            tx: Some(tx),
            overflow: VecDeque::new(),
            failed,
            aborted,
            writer_closed: false,
            fallback_preview: StreamPreviewAccumulator::new(),
            handle: Some(handle),
        }
    }

    /// Observe and enqueue a raw wire chunk without blocking or awaiting.
    ///
    /// Preserves strict FIFO order: any buffered overflow chunks are drained into the bounded
    /// channel first; if the channel is temporarily full, the chunk is queued in `overflow` so no
    /// chunk is ever dropped silently.
    pub fn push(&mut self, chunk: Bytes) {
        if chunk.is_empty() {
            return;
        }
        let _ = self.fallback_preview.observe_chunk(&chunk);
        if self.writer_closed || self.failed.load(Ordering::Acquire) {
            self.overflow.clear();
            return;
        }
        let Some(tx) = self.tx.as_ref() else {
            return;
        };

        // Drain any earlier overflow chunks first to guarantee strict FIFO write order.
        while let Some(front) = self.overflow.pop_front() {
            match tx.try_send(front) {
                Ok(()) => {}
                Err(TrySendError::Full(back)) => {
                    self.overflow.push_front(back);
                    self.overflow.push_back(chunk);
                    return;
                }
                Err(TrySendError::Closed(_)) => {
                    self.writer_closed = true;
                    self.overflow.clear();
                    return;
                }
            }
        }

        match tx.try_send(chunk) {
            Ok(()) => {}
            Err(TrySendError::Full(back)) => {
                self.overflow.push_back(back);
            }
            Err(TrySendError::Closed(_)) => {
                self.writer_closed = true;
                self.overflow.clear();
            }
        }
    }

    /// Cancel writing and remove any partial spill file on disk.
    pub fn abort(&mut self) {
        self.aborted.store(true, Ordering::Release);
        self.overflow.clear();
        self.tx.take();
    }

    /// Flush any remaining overflow chunks, close the writer, and wait for disk completion.
    ///
    /// Called only AFTER forwarding to the peer has finished so it never delays forwarding.
    /// Returns `Ok(BodySpillFinished)` on success, or `Err((warning, fallback_message))` if writing
    /// to disk failed.
    pub async fn finish(
        mut self,
        headers: Vec<(String, String)>,
        request_meta: Option<(String, String)>,
        status_code: Option<u16>,
    ) -> Result<HttpMessage, Box<(String, HttpMessage)>> {
        if let Some(tx) = self.tx.take() {
            while let Some(chunk) = self.overflow.pop_front() {
                if self.failed.load(Ordering::Acquire) || tx.send(chunk).await.is_err() {
                    self.overflow.clear();
                    break;
                }
            }
            drop(tx);
        }

        let res = match self.handle.take() {
            Some(handle) => match handle.await {
                Ok(inner) => inner,
                Err(err) => Err(err.to_string()),
            },
            None => Err("Spill writer handle missing".to_string()),
        };

        match res {
            Ok(finished) => Ok(finished.into_http_message(headers, request_meta, status_code)),
            Err(err) => {
                let mut msg = if let Some(status) = status_code {
                    self.fallback_preview.finalize(headers, status)
                } else {
                    let mut m = self.fallback_preview.finalize(headers, 0);
                    m.status_code = None;
                    if let Some((u, meth)) = request_meta {
                        m.url = Some(u);
                        m.method = Some(meth);
                    }
                    m
                };
                let warning = format!(
                    "{SPILL_WRITE_FAILED_WARNING_PREFIX} ({err}); capture contains only a 64 KiB preview."
                );
                msg.body_unavailable_reason = Some(warning.clone());
                Err(Box::new((warning, msg)))
            }
        }
    }
}

impl Drop for BodySpillWriter {
    fn drop(&mut self) {
        if self.tx.is_some() {
            self.aborted.store(true, Ordering::Release);
            self.overflow.clear();
            self.tx.take();
        }
    }
}

/// Non-blocking NDJSON spill writer for SSE events beyond the in-memory `MAX_CAPTURE / 2` budget.
pub struct EventSpillWriter {
    file_name: String,
    tx: Option<mpsc::Sender<String>>,
    overflow: VecDeque<String>,
    spilled_count: u64,
    failed: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    writer_closed: bool,
    handle: Option<JoinHandle<Result<u64, String>>>,
}

impl EventSpillWriter {
    /// Start an NDJSON spill file at `<bodies_dir>/<flow_id>.events.ndjson`.
    pub fn start(bodies_dir: PathBuf, flow_id: &str) -> Self {
        let file_name = spill_events_filename(flow_id);
        let (tx, mut rx) = mpsc::channel::<String>(EVENT_CHANNEL_CAPACITY);
        let failed = Arc::new(AtomicBool::new(false));
        let aborted = Arc::new(AtomicBool::new(false));
        let failed_bg = Arc::clone(&failed);
        let aborted_bg = Arc::clone(&aborted);
        let bg_name = file_name.clone();

        let handle = tokio::task::spawn_blocking(move || -> Result<u64, String> {
            let path = resolve_spill_path(&bodies_dir, &bg_name).map_err(|e| e.to_string())?;
            if let Err(err) = ensure_bodies_dir(&bodies_dir) {
                failed_bg.store(true, Ordering::Release);
                return Err(err.to_string());
            }
            let file = match File::create(&path) {
                Ok(f) => f,
                Err(err) => {
                    failed_bg.store(true, Ordering::Release);
                    return Err(err.to_string());
                }
            };
            restrict_file_permissions(&path);
            let mut writer = BufWriter::with_capacity(DISK_BUF_CAPACITY, file);
            let mut count = 0u64;

            while let Some(line) = rx.blocking_recv() {
                if aborted_bg.load(Ordering::Acquire) {
                    drop(writer);
                    let _ = fs::remove_file(&path);
                    return Err("Event spill aborted".to_string());
                }
                if let Err(err) = writer
                    .write_all(line.as_bytes())
                    .and_then(|()| writer.write_all(b"\n"))
                {
                    failed_bg.store(true, Ordering::Release);
                    drop(writer);
                    let _ = fs::remove_file(&path);
                    return Err(err.to_string());
                }
                count += 1;
                // Flush periodically so live readers can inspect spilled events while streaming.
                if (count.is_multiple_of(32) || rx.is_empty())
                    && let Err(err) = writer.flush()
                {
                    failed_bg.store(true, Ordering::Release);
                    drop(writer);
                    let _ = fs::remove_file(&path);
                    return Err(err.to_string());
                }
            }

            if aborted_bg.load(Ordering::Acquire) {
                drop(writer);
                let _ = fs::remove_file(&path);
                return Err("Event spill aborted".to_string());
            }
            if let Err(err) = writer.flush() {
                failed_bg.store(true, Ordering::Release);
                drop(writer);
                let _ = fs::remove_file(&path);
                return Err(err.to_string());
            }
            Ok(count)
        });

        Self {
            file_name,
            tx: Some(tx),
            overflow: VecDeque::new(),
            spilled_count: 0,
            failed,
            aborted,
            writer_closed: false,
            handle: Some(handle),
        }
    }

    /// Relative filename under `<data_dir>/bodies/`.
    #[must_use]
    pub fn file_name(&self) -> &str {
        &self.file_name
    }

    /// Number of events submitted to this spill writer so far.
    #[must_use]
    pub fn spilled_count(&self) -> u64 {
        self.spilled_count
    }

    /// True if the background writer hit an I/O error.
    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.writer_closed
    }

    /// Serialize and enqueue one [`SseEvent`] without blocking.
    pub fn push_event(&mut self, ev: &SseEvent) {
        if self.has_failed() {
            self.overflow.clear();
            return;
        }
        let Ok(line) = serde_json::to_string(ev) else {
            return;
        };
        let Some(tx) = self.tx.as_ref() else {
            return;
        };
        self.spilled_count += 1;

        while let Some(front) = self.overflow.pop_front() {
            match tx.try_send(front) {
                Ok(()) => {}
                Err(TrySendError::Full(back)) => {
                    self.overflow.push_front(back);
                    self.overflow.push_back(line);
                    return;
                }
                Err(TrySendError::Closed(_)) => {
                    self.writer_closed = true;
                    self.overflow.clear();
                    return;
                }
            }
        }

        match tx.try_send(line) {
            Ok(()) => {}
            Err(TrySendError::Full(back)) => {
                self.overflow.push_back(back);
            }
            Err(TrySendError::Closed(_)) => {
                self.writer_closed = true;
                self.overflow.clear();
            }
        }
    }

    /// Flush all queued event lines and wait for the disk writer to close.
    pub async fn finish(mut self) -> Result<u64, String> {
        if let Some(tx) = self.tx.take() {
            while let Some(line) = self.overflow.pop_front() {
                if self.failed.load(Ordering::Acquire) || tx.send(line).await.is_err() {
                    self.overflow.clear();
                    break;
                }
            }
            drop(tx);
        }
        match self.handle.take() {
            Some(handle) => match handle.await {
                Ok(res) => res,
                Err(err) => Err(err.to_string()),
            },
            None => Ok(self.spilled_count),
        }
    }

    /// Abort writing and remove any partial NDJSON file.
    pub fn abort(&mut self) {
        self.aborted.store(true, Ordering::Release);
        self.overflow.clear();
        self.tx.take();
    }
}

impl Drop for EventSpillWriter {
    fn drop(&mut self) {
        if self.tx.is_some() {
            self.aborted.store(true, Ordering::Release);
            self.overflow.clear();
            self.tx.take();
        }
    }
}
