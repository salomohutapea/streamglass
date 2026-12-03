//! 1-to-1 port of `backend/large_body.py` and `backend/body_preview.py`:
//! 64 KiB streaming preview threshold, 8 MiB buffering cap, bounded decompression preview,
//! preview-only contract for unretained bodies, and never truncating forwarded bytes.

use std::io::Read;

use base64::Engine as _;
use brotli::Decompressor as BrotliDecompressor;
use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};

use crate::models::{CoreError, HttpMessage, MAX_BODY, MAX_PREVIEW};

pub const MAX_BUFFERED_BODY: usize = MAX_BODY; // 8 MiB
pub const LARGE_BODY_PREVIEW_LIMIT: usize = MAX_PREVIEW; // 64 KiB

pub const LARGE_BODY_WARNING: &str = "Response body was streamed unchanged; capture contains only a bounded preview. Full body export and body editing are unavailable.";
pub const DECODED_LIMIT_REASON: &str =
    "Decoded body exceeds the 8 MiB inspection limit; forwarded bytes are unchanged.";
pub const STREAMED_BODY_REASON: &str = "Body was streamed; only headers are available.";
pub const BEFORE_STREAMING_REASON: &str =
    "Response body is unavailable before streaming; only headers and status can be edited.";
pub const MAP_LOCAL_LARGE_REASON: &str =
    "Large Map Local body; only headers and status can be edited.";

/// Decision made at `responseheaders` time for REST bodies (`large_body.py:35-52`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LargeBodyDecision {
    /// Body length is known and <= 8 MiB; buffer completely.
    Buffer,
    /// Content-Length is missing; defer streaming decision until buffered bytes exceed 8 MiB.
    DeferUnknownLength,
    /// Body exceeds 8 MiB or already switched to streaming; stream unchanged and keep 64 KiB preview.
    StreamWithPreview,
}

/// Decide whether a response should buffer or stream with a bounded 64 KiB preview (`large_body.py:39-51`).
pub fn decide_response_buffering(
    request_method: &str,
    status_code: u16,
    headers: &[(String, String)],
    already_streaming: bool,
) -> LargeBodyDecision {
    let is_sse = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("content-type")
            && v.to_ascii_lowercase().contains("text/event-stream")
    });
    if is_sse
        || request_method.eq_ignore_ascii_case("HEAD")
        || matches!(status_code, 101 | 204 | 304)
    {
        return LargeBodyDecision::Buffer;
    }
    if already_streaming {
        return LargeBodyDecision::StreamWithPreview;
    }
    let known_length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());
    match known_length {
        None => LargeBodyDecision::DeferUnknownLength,
        Some(len) if len <= MAX_BUFFERED_BODY => LargeBodyDecision::Buffer,
        Some(_) => LargeBodyDecision::StreamWithPreview,
    }
}

/// Read at most `limit + 1` bytes from a reader.
fn read_bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>, std::io::Error> {
    let cap = limit.saturating_add(1);
    let mut out = Vec::with_capacity(cap.min(64 * 1024));
    let mut limited = reader.take(cap as u64);
    limited.read_to_end(&mut out)?;
    Ok(out)
}

/// Bounded preview decompression matching `body_preview.py:7-40`.
/// Never alters wire bytes; reads at most `limit + 1` bytes so callers can detect overflow.
pub fn decode_preview(raw: &[u8], encoding: &str, limit: usize) -> Result<Vec<u8>, CoreError> {
    let enc = encoding.trim().to_ascii_lowercase();
    match enc.as_str() {
        "" | "identity" => Ok(raw[..raw.len().min(limit.saturating_add(1))].to_vec()),
        "gzip" => {
            let decoder = MultiGzDecoder::new(raw);
            read_bounded(decoder, limit)
                .map_err(|e| CoreError::Validation(format!("Invalid gzip body: {e}")))
        }
        "deflate" => {
            let zlib_res = read_bounded(ZlibDecoder::new(raw), limit);
            match zlib_res {
                Ok(bytes) => Ok(bytes),
                Err(_) => read_bounded(DeflateDecoder::new(raw), limit)
                    .map_err(|e| CoreError::Validation(format!("Invalid deflate body: {e}"))),
            }
        }
        "deflateraw" => read_bounded(DeflateDecoder::new(raw), limit)
            .map_err(|e| CoreError::Validation(format!("Invalid deflate body: {e}"))),
        "br" => {
            let decoder = BrotliDecompressor::new(raw, 4096);
            read_bounded(decoder, limit)
                .map_err(|e| CoreError::Validation(format!("Incomplete Brotli body: {e}")))
        }
        "zstd" => {
            let mut decoder = zstd::stream::read::Decoder::new(raw)
                .map_err(|e| CoreError::Validation(format!("Invalid zstd body: {e}")))?;
            let _ = decoder.window_log_max(23); // 8 MiB max window
            read_bounded(decoder, limit)
                .map_err(|e| CoreError::Validation(format!("Invalid zstd body: {e}")))
        }
        _ => Err(CoreError::Validation(
            "Unsupported content encoding".to_string(),
        )),
    }
}

/// Compute decoded (`size`) and wire (`encodedSize`) byte counts (`service.py:135-148`).
pub fn body_sizes(headers: &[(String, String)], raw: &[u8], limited: bool) -> (Option<u64>, u64) {
    let encoded = raw.len() as u64;
    let encoding = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if encoding.is_empty() || encoding == "identity" {
        return (Some(encoded), encoded);
    }
    if limited {
        return (None, encoded);
    }
    match decode_preview(raw, &encoding, MAX_BUFFERED_BODY) {
        Ok(decoded) if decoded.len() <= MAX_BUFFERED_BODY => (Some(decoded.len() as u64), encoded),
        _ => (None, encoded),
    }
}

/// Build an [`HttpMessage`] for retention matching `service.py:109-132` and `body_preview.py:43-53`.
/// Retained limits never truncate forwarded wire bytes.
pub fn build_message_value(
    headers: Vec<(String, String)>,
    raw: Option<&[u8]>,
    is_streamed: bool,
    request_meta: Option<(&str, &str)>,
    status_code: Option<u16>,
) -> HttpMessage {
    let (url, method) = match request_meta {
        Some((u, m)) => (Some(u.to_string()), Some(m.to_string())),
        None => (None, None),
    };

    let Some(raw) = raw else {
        if is_streamed {
            return HttpMessage {
                headers,
                body: String::new(),
                body_base64: String::new(),
                url,
                method,
                status_code,
                body_unavailable: Some(true),
                body_unavailable_reason: Some(STREAMED_BODY_REASON.to_string()),
                ..Default::default()
            };
        }
        let (size, encoded_size) = body_sizes(&headers, &[], false);
        return HttpMessage {
            headers,
            body: String::new(),
            body_base64: String::new(),
            url,
            method,
            status_code,
            size,
            encoded_size: Some(encoded_size),
            ..Default::default()
        };
    };

    let mut limited = raw.len() > MAX_BUFFERED_BODY;
    let mut body = String::new();
    let mut preview = String::new();

    if limited {
        preview = String::from_utf8_lossy(&raw[..raw.len().min(MAX_PREVIEW)]).into_owned();
    } else {
        let encoding = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        match decode_preview(raw, encoding, MAX_BUFFERED_BODY) {
            Ok(decoded) if decoded.len() > MAX_BUFFERED_BODY => {
                limited = true;
                preview = String::from_utf8_lossy(&decoded[..decoded.len().min(MAX_PREVIEW)])
                    .into_owned();
            }
            Ok(decoded) => {
                body = String::from_utf8_lossy(&decoded).into_owned();
            }
            Err(_) => {
                // Invalid or unsupported encodings stay opaque, as on the wire (`service.py:120-121`).
                body =
                    String::from_utf8_lossy(&raw[..raw.len().min(MAX_BUFFERED_BODY)]).into_owned();
            }
        }
    }

    let body_base64 = if raw.len() > MAX_BUFFERED_BODY {
        String::new()
    } else {
        base64::engine::general_purpose::STANDARD.encode(raw)
    };

    let (size, encoded_size) = if is_streamed {
        (None, None)
    } else {
        let (s, e) = body_sizes(&headers, raw, limited);
        (s, Some(e))
    };

    HttpMessage {
        headers,
        body,
        body_base64,
        url,
        method,
        status_code,
        size,
        encoded_size,
        body_unavailable: if limited || is_streamed {
            Some(true)
        } else {
            None
        },
        body_unavailable_reason: if is_streamed {
            Some(STREAMED_BODY_REASON.to_string())
        } else if limited {
            Some(DECODED_LIMIT_REASON.to_string())
        } else {
            None
        },
        body_preview: if limited { Some(preview) } else { None },
        ..Default::default()
    }
}

/// Build an [`HttpMessage`] for pre-streaming header rules (`large_body.py:54-56`).
pub fn pre_streaming_header_message(
    headers: Vec<(String, String)>,
    status_code: u16,
) -> HttpMessage {
    HttpMessage {
        headers,
        body: String::new(),
        body_base64: String::new(),
        status_code: Some(status_code),
        body_unavailable: Some(true),
        body_unavailable_reason: Some(BEFORE_STREAMING_REASON.to_string()),
        ..Default::default()
    }
}

/// Accumulates up to 64 KiB of preview bytes for an unretained streamed REST response (`large_body.py:53-96`).
/// Forwarded chunks are NEVER modified or truncated.
#[derive(Debug, Clone, Default)]
pub struct StreamPreviewAccumulator {
    pub preview: Vec<u8>,
    pub total_bytes: u64,
    pub warning_emitted: bool,
}

impl StreamPreviewAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe a forwarded response chunk without altering it (`large_body.py:70-78`).
    /// Returns `Some(LARGE_BODY_WARNING)` the first time a chunk is observed.
    pub fn observe_chunk(&mut self, chunk: &[u8]) -> Option<&'static str> {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);
        let remaining = LARGE_BODY_PREVIEW_LIMIT.saturating_sub(self.preview.len());
        if remaining > 0 {
            let take = remaining.min(chunk.len());
            self.preview.extend_from_slice(&chunk[..take]);
        }
        if !self.warning_emitted {
            self.warning_emitted = true;
            Some(LARGE_BODY_WARNING)
        } else {
            None
        }
    }

    /// Finalize into a preview-only [`HttpMessage`] (`large_body.py:81-96`).
    pub fn finalize(&self, headers: Vec<(String, String)>, status_code: u16) -> HttpMessage {
        let preview_bytes = self.preview.len() as u64;
        let preview_text = String::from_utf8_lossy(&self.preview).into_owned();
        HttpMessage {
            headers,
            body: String::new(),
            body_base64: String::new(),
            status_code: Some(status_code),
            body_unavailable: Some(true),
            body_bytes: Some(self.total_bytes),
            body_preview: Some(preview_text),
            body_preview_bytes: Some(preview_bytes),
            body_preview_encoding: Some("raw-utf8".to_string()),
            ..Default::default()
        }
    }
}

/// Validate header/status-only edit on a streamed large response (`large_body.py:10-24`).
pub fn validate_streamed_header_edit(
    original_headers: &[(String, String)],
    edited_headers: &[(String, String)],
    edited_status: u16,
    has_body_edit: bool,
) -> Result<(), CoreError> {
    if has_body_edit {
        return Err(CoreError::Validation(
            "Response body editing is unavailable for large or unknown-length streamed responses; edit only headers and status."
                .to_string(),
        ));
    }
    if !matches!(edited_status, 204 | 304) {
        for name in ["content-length", "transfer-encoding", "content-encoding"] {
            let orig_vals: Vec<&str> = original_headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect();
            let edit_vals: Vec<&str> = edited_headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
                .collect();
            if orig_vals != edit_vals {
                return Err(CoreError::Validation(format!(
                    "Cannot edit {name} without the complete streamed body."
                )));
            }
        }
    }
    Ok(())
}
