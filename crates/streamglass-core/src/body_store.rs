//! Disk-backed spill storage for large HTTP bodies (> 8 MiB) and spilled SSE events.
//!
//! Files live under `<data_dir>/bodies/`:
//! - Live capture bodies: `<safe_flow_id>.req` and `<safe_flow_id>.resp` (raw wire bytes)
//! - Live spilled SSE events: `<safe_flow_id>.events.ndjson` (one JSON `SseEvent` per line)
//! - Saved-session snapshots: `sessions/<safe_session_id>/<filename>`
//!
//! Raw wire bytes (still `Content-Encoding` encoded) are written to disk off the forwarding path
//! and decoded lazily when read via [`load_body_from_file`] or [`EngineState::load_full_body`].

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use brotli::Decompressor as BrotliDecompressor;
use bytes::Bytes;
use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};

use crate::large_body::LARGE_BODY_PREVIEW_LIMIT;
use crate::models::{CaptureRecord, CoreError, HttpMessage, SseEvent};

/// Subdirectory under the application data directory holding spilled body & event files.
pub const BODIES_SUBDIR: &str = "bodies";
/// Subdirectory under [`BODIES_SUBDIR`] holding immutable copies owned by saved sessions.
pub const SESSIONS_SUBDIR: &str = "sessions";
/// Suffix for spilled SSE event NDJSON files.
pub const EVENTS_SPILL_SUFFIX: &str = "events.ndjson";
/// Upper bound for automatic decoded-size probing on finalize (1 GiB).
/// Protects background finalization against multi-gigabyte decompression bombs; explicit
/// [`load_body_from_file`] calls still decode the full file on demand.
const MAX_PROBE_DECODED_BYTES: u64 = 1024 * 1024 * 1024;
/// Streaming buffer size used during probe/copy operations.
const STREAM_BUF_SIZE: usize = 64 * 1024;

/// Which HTTP message side a spilled body belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BodySide {
    Request,
    Response,
}

impl BodySide {
    /// File extension used under `<data_dir>/bodies/`.
    #[must_use]
    pub const fn ext(self) -> &'static str {
        match self {
            Self::Request => "req",
            Self::Response => "resp",
        }
    }

    /// Lowercase label matching API/MCP stage names (`"request"` / `"response"`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Response => "response",
        }
    }

    /// Parse `"request"` or `"response"`.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        match s {
            "request" => Ok(Self::Request),
            "response" => Ok(Self::Response),
            _ => Err(CoreError::Validation(
                "stage must be request or response".to_string(),
            )),
        }
    }
}

/// Result of probing a finished spill file for its bounded preview and decoded length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpillProbe {
    pub preview_text: String,
    pub preview_bytes: u64,
    pub preview_encoding: String,
    pub decoded_size: Option<u64>,
}

/// Sanitize an identifier for safe use inside a filename (ASCII alphanumerics, `.`, `-`, `_`).
#[must_use]
pub fn sanitize_id_component(id: &str) -> String {
    let mut out = String::with_capacity(id.len().min(128));
    for ch in id.chars().take(128) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

/// Canonical relative filename for a live capture body spill file.
#[must_use]
pub fn spill_body_filename(flow_id: &str, side: BodySide) -> String {
    format!("{}.{}", sanitize_id_component(flow_id), side.ext())
}

/// Canonical relative filename for a live capture spilled SSE events NDJSON file.
#[must_use]
pub fn spill_events_filename(flow_id: &str) -> String {
    format!("{}.{}", sanitize_id_component(flow_id), EVENTS_SPILL_SUFFIX)
}

/// Canonical relative path for a session-owned copy of a spill file.
#[must_use]
pub fn session_spill_relpath(session_id: &str, basename: &str) -> String {
    format!(
        "{SESSIONS_SUBDIR}/{}/{basename}",
        sanitize_id_component(session_id)
    )
}

fn is_safe_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains('\0')
        && !seg.contains('/')
        && !seg.contains('\\')
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// Validate and resolve a relative spill path inside `bodies_dir`.
///
/// Only accepts either `<safe_filename>` (live capture) or
/// `sessions/<safe_session_id>/<safe_filename>` (saved archive).
pub fn resolve_spill_path(bodies_dir: &Path, rel: &str) -> Result<PathBuf, CoreError> {
    if rel.is_empty() || rel.contains('\\') || rel.contains('\0') {
        return Err(CoreError::Validation("Invalid spill file path".to_string()));
    }
    let parts: Vec<&str> = rel.split('/').collect();
    match parts.as_slice() {
        [file] if is_safe_segment(file) => Ok(bodies_dir.join(file)),
        [SESSIONS_SUBDIR, session_id, file]
            if is_safe_segment(session_id) && is_safe_segment(file) =>
        {
            Ok(bodies_dir.join(SESSIONS_SUBDIR).join(session_id).join(file))
        }
        _ => Err(CoreError::Validation("Invalid spill file path".to_string())),
    }
}

/// Ensure `bodies_dir` exists with owner-only (`0700`) permissions on Unix.
pub fn ensure_bodies_dir(bodies_dir: &Path) -> Result<(), CoreError> {
    fs::create_dir_all(bodies_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(bodies_dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Set owner-only (`0600`) permissions on a newly created spill file on Unix.
pub fn restrict_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Extract the trimmed, lowercased `Content-Encoding` header value (or empty string).
#[must_use]
pub fn message_content_encoding(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Convert raw bytes to an owned UTF-8 `String` (lossy), fast-pathing valid UTF-8.
#[must_use]
pub fn bytes_to_utf8_lossy(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(raw.len().saturating_add(raw.len() / 2));
    for chunk in raw.utf8_chunks() {
        out.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    out
}

/// Decode a complete wire byte slice according to `Content-Encoding` without a size cap.
///
/// Unsupported or malformed encodings return `Err`, allowing callers to fall back to raw wire
/// bytes when appropriate.
pub fn decode_body_bytes(raw: &[u8], encoding: &str) -> Result<Vec<u8>, CoreError> {
    let enc = encoding.trim().to_ascii_lowercase();
    match enc.as_str() {
        "" | "identity" => Ok(raw.to_vec()),
        "gzip" => {
            let mut out = Vec::new();
            MultiGzDecoder::new(raw)
                .read_to_end(&mut out)
                .map_err(|e| CoreError::Validation(format!("Invalid gzip body: {e}")))?;
            Ok(out)
        }
        "deflate" => {
            let mut out = Vec::new();
            match ZlibDecoder::new(raw).read_to_end(&mut out) {
                Ok(_) => Ok(out),
                Err(_) => {
                    let mut raw_out = Vec::new();
                    DeflateDecoder::new(raw)
                        .read_to_end(&mut raw_out)
                        .map_err(|e| CoreError::Validation(format!("Invalid deflate body: {e}")))?;
                    Ok(raw_out)
                }
            }
        }
        "deflateraw" => {
            let mut out = Vec::new();
            DeflateDecoder::new(raw)
                .read_to_end(&mut out)
                .map_err(|e| CoreError::Validation(format!("Invalid deflate body: {e}")))?;
            Ok(out)
        }
        "br" => {
            let mut out = Vec::new();
            BrotliDecompressor::new(raw, 4096)
                .read_to_end(&mut out)
                .map_err(|e| CoreError::Validation(format!("Incomplete Brotli body: {e}")))?;
            Ok(out)
        }
        "zstd" => {
            let mut decoder = zstd::stream::read::Decoder::new(raw)
                .map_err(|e| CoreError::Validation(format!("Invalid zstd body: {e}")))?;
            let mut out = Vec::new();
            decoder
                .read_to_end(&mut out)
                .map_err(|e| CoreError::Validation(format!("Invalid zstd body: {e}")))?;
            Ok(out)
        }
        _ => Err(CoreError::Validation(
            "Unsupported content encoding".to_string(),
        )),
    }
}

/// Stream-decode a file from disk into a preview (up to `preview_limit` bytes) and decoded byte
/// count using only a fixed 64 KiB buffer in RAM.
fn probe_reader(
    mut reader: impl Read,
    preview_limit: usize,
) -> Result<(Vec<u8>, Option<u64>), io::Error> {
    let mut buf = [0u8; STREAM_BUF_SIZE];
    let mut preview = Vec::with_capacity(preview_limit.min(STREAM_BUF_SIZE));
    let mut total: u64 = 0;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok((preview, Some(total)));
        }
        let rem = preview_limit.saturating_sub(preview.len());
        if rem > 0 {
            preview.extend_from_slice(&buf[..n.min(rem)]);
        }
        total = total.saturating_add(n as u64);
        if total > MAX_PROBE_DECODED_BYTES {
            return Ok((preview, None));
        }
    }
}

/// Probe a completed spill file on disk to extract its 64 KiB preview and decoded byte length
/// without holding the full file in RAM.
pub fn probe_spill_file(
    path: &Path,
    content_encoding: &str,
    preview_limit: usize,
) -> Result<SpillProbe, CoreError> {
    let limit = preview_limit.clamp(1, LARGE_BODY_PREVIEW_LIMIT);
    let enc = content_encoding.trim().to_ascii_lowercase();
    let meta_len = fs::metadata(path)?.len();

    if enc.is_empty() || enc == "identity" {
        let mut file = File::open(path)?;
        let mut preview = vec![0u8; limit.min(meta_len as usize)];
        let mut filled = 0usize;
        while filled < preview.len() {
            let n = file.read(&mut preview[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        preview.truncate(filled);
        let preview_bytes = preview.len() as u64;
        return Ok(SpillProbe {
            preview_text: bytes_to_utf8_lossy(&preview),
            preview_bytes,
            preview_encoding: "raw-utf8".to_string(),
            decoded_size: Some(meta_len),
        });
    }

    let decoded_attempt: Result<(Vec<u8>, Option<u64>), io::Error> = match enc.as_str() {
        "gzip" => File::open(path)
            .and_then(|f| probe_reader(MultiGzDecoder::new(BufReader::new(f)), limit)),
        "deflate" => {
            let zlib = File::open(path)
                .and_then(|f| probe_reader(ZlibDecoder::new(BufReader::new(f)), limit));
            match zlib {
                Ok(res) => Ok(res),
                Err(_) => File::open(path)
                    .and_then(|f| probe_reader(DeflateDecoder::new(BufReader::new(f)), limit)),
            }
        }
        "deflateraw" => File::open(path)
            .and_then(|f| probe_reader(DeflateDecoder::new(BufReader::new(f)), limit)),
        "br" => File::open(path)
            .and_then(|f| probe_reader(BrotliDecompressor::new(BufReader::new(f), 4096), limit)),
        "zstd" => File::open(path).and_then(|f| {
            let decoder = zstd::stream::read::Decoder::new(BufReader::new(f))?;
            probe_reader(decoder, limit)
        }),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Unsupported content encoding",
        )),
    };

    match decoded_attempt {
        Ok((preview, decoded_size)) => {
            let preview_bytes = preview.len() as u64;
            Ok(SpillProbe {
                preview_text: bytes_to_utf8_lossy(&preview),
                preview_bytes,
                preview_encoding: "utf8".to_string(),
                decoded_size,
            })
        }
        Err(_) => {
            // Invalid or unsupported encoding stays opaque, matching `build_message_value`.
            let mut file = File::open(path)?;
            let mut preview = vec![0u8; limit.min(meta_len as usize)];
            let mut filled = 0usize;
            while filled < preview.len() {
                let n = file.read(&mut preview[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            preview.truncate(filled);
            let preview_bytes = preview.len() as u64;
            Ok(SpillProbe {
                preview_text: bytes_to_utf8_lossy(&preview),
                preview_bytes,
                preview_encoding: "raw-utf8".to_string(),
                decoded_size: None,
            })
        }
    }
}

/// Synchronously write raw wire bytes to a body spill file and return its relative filename.
pub fn write_body_file(
    bodies_dir: &Path,
    flow_id: &str,
    side: BodySide,
    raw: &[u8],
) -> Result<String, CoreError> {
    ensure_bodies_dir(bodies_dir)?;
    let filename = spill_body_filename(flow_id, side);
    let path = resolve_spill_path(bodies_dir, &filename)?;
    let mut file = File::create(&path)?;
    restrict_file_permissions(&path);
    file.write_all(raw)?;
    file.flush()?;
    Ok(filename)
}

/// Read the raw wire bytes of a spilled body file.
pub fn load_raw_body_from_file(bodies_dir: &Path, rel: &str) -> Result<Bytes, CoreError> {
    let path = resolve_spill_path(bodies_dir, rel)?;
    let data = fs::read(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            CoreError::NotFound(format!("Stored body file not found: {rel}"))
        } else {
            CoreError::Io(e)
        }
    })?;
    Ok(Bytes::from(data))
}

/// Read a byte range `[offset, offset + len)` from a raw spill file.
pub fn read_body_range_from_file(
    bodies_dir: &Path,
    rel: &str,
    offset: u64,
    len: usize,
) -> Result<Bytes, CoreError> {
    let path = resolve_spill_path(bodies_dir, rel)?;
    let mut file = File::open(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            CoreError::NotFound(format!("Stored body file not found: {rel}"))
        } else {
            CoreError::Io(e)
        }
    })?;
    let file_len = file.metadata()?.len();
    if offset >= file_len || len == 0 {
        return Ok(Bytes::new());
    }
    file.seek(SeekFrom::Start(offset))?;
    let to_read = (file_len - offset).min(len as u64) as usize;
    let mut buf = vec![0u8; to_read];
    let mut filled = 0usize;
    while filled < to_read {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(Bytes::from(buf))
}

/// Read a spilled body file and decode its `Content-Encoding` (`gzip`, `deflate`, `br`, `zstd`,
/// or `identity`). Unsupported/malformed encodings return the raw wire bytes (matching buffered
/// capture retention).
pub fn load_body_from_file(
    bodies_dir: &Path,
    rel: &str,
    content_encoding: &str,
) -> Result<Bytes, CoreError> {
    let path = resolve_spill_path(bodies_dir, rel)?;
    let enc = content_encoding.trim().to_ascii_lowercase();
    if enc.is_empty() || enc == "identity" {
        return load_raw_body_from_file(bodies_dir, rel);
    }

    let raw = fs::read(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            CoreError::NotFound(format!("Stored body file not found: {rel}"))
        } else {
            CoreError::Io(e)
        }
    })?;
    match decode_body_bytes(&raw, &enc) {
        Ok(decoded) => Ok(Bytes::from(decoded)),
        Err(_) => Ok(Bytes::from(raw)),
    }
}

/// Load a decoded body for an [`HttpMessage`], reading from disk if `body_file` is set or
/// decoding the in-memory `body_base64` / `body`.
pub fn load_message_full_body(
    bodies_dir: Option<&Path>,
    msg: &HttpMessage,
) -> Result<Bytes, CoreError> {
    use base64::Engine as _;

    if let Some(rel) = msg.body_file.as_deref().filter(|s| !s.is_empty()) {
        let dir = bodies_dir.ok_or_else(|| {
            CoreError::NotFound("Body spill directory is unavailable".to_string())
        })?;
        let enc = message_content_encoding(&msg.headers);
        return load_body_from_file(dir, rel, &enc);
    }
    if msg.body_unavailable.unwrap_or(false) {
        return Err(CoreError::Validation(
            "Body was not retained for this message.".to_string(),
        ));
    }
    if !msg.body.is_empty() {
        return Ok(Bytes::copy_from_slice(msg.body.as_bytes()));
    }
    if !msg.body_base64.is_empty() {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&msg.body_base64)
            .map_err(|_| CoreError::Validation("Invalid base64 body".to_string()))?;
        let enc = message_content_encoding(&msg.headers);
        if enc.is_empty() || enc == "identity" {
            return Ok(Bytes::from(raw));
        }
        return match decode_body_bytes(&raw, &enc) {
            Ok(decoded) => Ok(Bytes::from(decoded)),
            Err(_) => Ok(Bytes::from(raw)),
        };
    }
    Ok(Bytes::new())
}

/// Load raw wire bytes for an [`HttpMessage`], reading from disk if `body_file` is set or
/// decoding the in-memory `body_base64` / `body`.
pub fn load_message_raw_body(
    bodies_dir: Option<&Path>,
    msg: &HttpMessage,
) -> Result<Bytes, CoreError> {
    use base64::Engine as _;

    if let Some(rel) = msg.body_file.as_deref().filter(|s| !s.is_empty()) {
        let dir = bodies_dir.ok_or_else(|| {
            CoreError::NotFound("Body spill directory is unavailable".to_string())
        })?;
        return load_raw_body_from_file(dir, rel);
    }
    if msg.body_unavailable.unwrap_or(false) {
        return Err(CoreError::Validation(
            "Body was not retained for this message.".to_string(),
        ));
    }
    if !msg.body_base64.is_empty() {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&msg.body_base64)
            .map_err(|_| CoreError::Validation("Invalid base64 body".to_string()))?;
        return Ok(Bytes::from(raw));
    }
    Ok(Bytes::copy_from_slice(msg.body.as_bytes()))
}

/// Hydrate a single [`HttpMessage`] in place if its body is stored on disk.
///
/// When `include_base64` is `true`, both `body` (decoded UTF-8 lossy) and `body_base64` (raw wire
/// bytes) are populated; when `false`, only `body` is populated (saving ~1.33x memory/chars for
/// text-only readers like MCP pagination unless the raw body is non-UTF-8).
pub fn hydrate_message_from_disk(
    bodies_dir: Option<&Path>,
    msg: &mut HttpMessage,
    include_base64: bool,
) -> Result<bool, CoreError> {
    use base64::Engine as _;

    let Some(rel) = msg.body_file.clone().filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    let dir = bodies_dir
        .ok_or_else(|| CoreError::NotFound("Body spill directory is unavailable".to_string()))?;
    let raw = load_raw_body_from_file(dir, &rel)?;
    let enc = message_content_encoding(&msg.headers);
    let (decoded_bytes, decoded_ok) = if enc.is_empty() || enc == "identity" {
        (raw.clone(), true)
    } else {
        match decode_body_bytes(&raw, &enc) {
            Ok(d) => (Bytes::from(d), true),
            Err(_) => (raw.clone(), false),
        }
    };
    msg.encoded_size = Some(raw.len() as u64);
    if decoded_ok {
        msg.size = Some(decoded_bytes.len() as u64);
    }
    msg.body = bytes_to_utf8_lossy(&decoded_bytes);
    if include_base64 {
        msg.body_base64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    }
    Ok(true)
}

/// Read all spilled SSE events from `<bodies_dir>/<rel>`.
pub fn load_spilled_events(bodies_dir: &Path, rel: &str) -> Result<Vec<SseEvent>, CoreError> {
    let path = resolve_spill_path(bodies_dir, rel)?;
    let file = File::open(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            CoreError::NotFound(format!("Stored events file not found: {rel}"))
        } else {
            CoreError::Io(e)
        }
    })?;
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let ev: SseEvent = serde_json::from_str(&line)?;
        events.push(ev);
    }
    Ok(events)
}

/// Stream a page of spilled SSE events after `after_sequence` (up to `limit`), returning
/// `(events, has_more)`.
pub fn load_spilled_events_page(
    bodies_dir: &Path,
    rel: &str,
    after_sequence: u64,
    limit: usize,
) -> Result<(Vec<SseEvent>, bool), CoreError> {
    let path = resolve_spill_path(bodies_dir, rel)?;
    let file = File::open(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            CoreError::NotFound(format!("Stored events file not found: {rel}"))
        } else {
            CoreError::Io(e)
        }
    })?;
    let reader = BufReader::new(file);
    let mut out = Vec::with_capacity(limit.min(100));
    let mut has_more = false;
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let ev: SseEvent = serde_json::from_str(&line)?;
        if ev.sequence > after_sequence {
            if out.len() < limit {
                out.push(ev);
            } else {
                has_more = true;
                break;
            }
        }
    }
    Ok((out, has_more))
}

/// Find one spilled SSE event by `sequence` without loading all events into memory.
pub fn load_spilled_event_by_seq(
    bodies_dir: &Path,
    rel: &str,
    sequence: u64,
) -> Result<Option<SseEvent>, CoreError> {
    let path = resolve_spill_path(bodies_dir, rel)?;
    let file = File::open(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            CoreError::NotFound(format!("Stored events file not found: {rel}"))
        } else {
            CoreError::Io(e)
        }
    })?;
    let reader = BufReader::new(file);
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let ev: SseEvent = serde_json::from_str(&line)?;
        if ev.sequence == sequence {
            return Ok(Some(ev));
        }
        if ev.sequence > sequence {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Best-effort remove a single relative spill file under `bodies_dir`.
pub fn remove_spill_file(bodies_dir: &Path, rel: &str) {
    if let Ok(path) = resolve_spill_path(bodies_dir, rel) {
        let _ = fs::remove_file(path);
    }
}

/// Best-effort remove all live spill files associated with a capture ID (both explicit references
/// on the record if provided and the canonical `<id>.req`/`.resp`/`.events.ndjson` paths).
pub fn remove_spill_files_for_id(bodies_dir: &Path, record_id: &str) {
    remove_spill_file(
        bodies_dir,
        &spill_body_filename(record_id, BodySide::Request),
    );
    remove_spill_file(
        bodies_dir,
        &spill_body_filename(record_id, BodySide::Response),
    );
    remove_spill_file(bodies_dir, &spill_events_filename(record_id));
}

/// Best-effort remove all live spill files referenced by a [`CaptureRecord`].
pub fn remove_record_spill_files(bodies_dir: &Path, record: &CaptureRecord) {
    if let Some(rel) = record
        .request
        .as_ref()
        .and_then(|m| m.body_file.as_deref())
        .filter(|s| !s.starts_with("sessions/"))
    {
        remove_spill_file(bodies_dir, rel);
    }
    if let Some(rel) = record
        .response
        .as_ref()
        .and_then(|m| m.body_file.as_deref())
        .filter(|s| !s.starts_with("sessions/"))
    {
        remove_spill_file(bodies_dir, rel);
    }
    if let Some(rel) = record
        .events_file
        .as_deref()
        .filter(|s| !s.starts_with("sessions/"))
    {
        remove_spill_file(bodies_dir, rel);
    }
    remove_spill_files_for_id(bodies_dir, &record.id);
}

/// Copy a live spill file into `bodies/sessions/<session_id>/<basename>` and return the new
/// relative path.
pub fn copy_spill_for_session(
    bodies_dir: &Path,
    session_id: &str,
    rel: &str,
) -> Result<String, CoreError> {
    let src = resolve_spill_path(bodies_dir, rel)?;
    let basename = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| CoreError::Validation("Invalid spill file name".to_string()))?;
    let dst_rel = session_spill_relpath(session_id, basename);
    let dst = resolve_spill_path(bodies_dir, &dst_rel)?;
    if let Some(parent) = dst.parent() {
        ensure_bodies_dir(parent)?;
    }
    fs::copy(&src, &dst)?;
    restrict_file_permissions(&dst);
    Ok(dst_rel)
}

/// Best-effort remove `bodies/sessions/<session_id>` when a saved session is deleted.
pub fn remove_session_spill_dir(bodies_dir: &Path, session_id: &str) {
    let safe = sanitize_id_component(session_id);
    let dir = bodies_dir.join(SESSIONS_SUBDIR).join(safe);
    let _ = fs::remove_dir_all(dir);
}

/// Remove every top-level file in `bodies_dir` not in `live_files` and every subdirectory in
/// `bodies_dir/sessions/` not in `live_sessions`. Returns the number of removed items.
pub fn cleanup_orphan_spill_files(
    bodies_dir: &Path,
    live_files: &HashSet<String>,
    live_sessions: &HashSet<String>,
) -> usize {
    let mut removed = 0usize;
    if let Ok(entries) = fs::read_dir(bodies_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str == SESSIONS_SUBDIR && path.is_dir() {
                continue;
            }
            if path.is_file() {
                if !live_files.contains(name_str) && fs::remove_file(&path).is_ok() {
                    removed += 1;
                }
            } else if path.is_dir() && fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
    }
    let sessions_root = bodies_dir.join(SESSIONS_SUBDIR);
    if let Ok(entries) = fs::read_dir(&sessions_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !live_sessions.contains(name_str) {
                let ok = if path.is_dir() {
                    fs::remove_dir_all(&path).is_ok()
                } else {
                    fs::remove_file(&path).is_ok()
                };
                if ok {
                    removed += 1;
                }
            }
        }
    }
    removed
}

/// Collect relative live spill filenames referenced by a [`CaptureRecord`].
pub fn collect_record_live_files(record: &CaptureRecord, out: &mut HashSet<String>) {
    if let Some(rel) = record
        .request
        .as_ref()
        .and_then(|m| m.body_file.as_deref())
        .filter(|s| !s.is_empty() && !s.starts_with("sessions/"))
    {
        out.insert(rel.to_string());
    }
    if let Some(rel) = record
        .response
        .as_ref()
        .and_then(|m| m.body_file.as_deref())
        .filter(|s| !s.is_empty() && !s.starts_with("sessions/"))
    {
        out.insert(rel.to_string());
    }
    if let Some(rel) = record
        .events_file
        .as_deref()
        .filter(|s| !s.is_empty() && !s.starts_with("sessions/"))
    {
        out.insert(rel.to_string());
    }
}
