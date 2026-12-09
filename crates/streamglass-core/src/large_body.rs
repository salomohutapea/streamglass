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
pub const SPILL_WRITE_FAILED_WARNING_PREFIX: &str =
    "Body was streamed unchanged, but saving the full body to disk failed";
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

/// Convert `raw` to an owned UTF-8 `String`, replacing invalid byte sequences with U+FFFD.
///
/// Fast-paths valid UTF-8 and pre-allocates `raw.len() + raw.len() / 2` for invalid UTF-8 so
/// large binary payloads avoid repeated growth reallocations.
fn from_utf8_lossy_owned(raw: &[u8]) -> String {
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

    let encoded_len = raw.len() as u64;
    let encoding = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    let trimmed_encoding = encoding.trim();
    let identity = trimmed_encoding.is_empty() || trimmed_encoding.eq_ignore_ascii_case("identity");

    // The body is decoded at most once; the preview text and the decoded size both come from it.
    let mut limited = raw.len() > MAX_BUFFERED_BODY;
    let mut body = String::new();
    let mut preview = String::new();
    let mut decoded_size: Option<u64> = None;

    if limited {
        preview = from_utf8_lossy_owned(&raw[..raw.len().min(MAX_PREVIEW)]);
    } else if identity {
        body = from_utf8_lossy_owned(raw);
        decoded_size = Some(encoded_len);
    } else {
        match decode_preview(raw, encoding, MAX_BUFFERED_BODY) {
            Ok(decoded) if decoded.len() > MAX_BUFFERED_BODY => {
                limited = true;
                preview = from_utf8_lossy_owned(&decoded[..decoded.len().min(MAX_PREVIEW)]);
            }
            Ok(decoded) => {
                let decoded_len = decoded.len() as u64;
                body = match String::from_utf8(decoded) {
                    Ok(s) => s,
                    Err(err) => from_utf8_lossy_owned(err.as_bytes()),
                };
                decoded_size = Some(decoded_len);
            }
            Err(_) => {
                // Invalid or unsupported encodings stay opaque, as on the wire (`service.py:120-121`).
                body = from_utf8_lossy_owned(raw);
            }
        }
    }

    let body_base64 = if raw.len() > MAX_BUFFERED_BODY {
        String::new()
    } else {
        base64::engine::general_purpose::STANDARD.encode(raw)
    };

    // Same result as `body_sizes(&headers, raw, limited)` without decoding a second time.
    let (size, encoded_size) = if is_streamed {
        (None, None)
    } else if identity {
        (Some(encoded_len), Some(encoded_len))
    } else {
        (decoded_size.filter(|_| !limited), Some(encoded_len))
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
        let preview_text = from_utf8_lossy_owned(&self.preview);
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

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::{GzEncoder, ZlibEncoder};

    use super::*;

    /// The pre-optimization implementation, which decoded an encoded body twice.
    fn reference_build_message_value(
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
                    body = String::from_utf8_lossy(&raw[..raw.len().min(MAX_BUFFERED_BODY)])
                        .into_owned();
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

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(bytes).unwrap();
        enc.finish().unwrap()
    }

    fn zlib(bytes: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(bytes).unwrap();
        enc.finish().unwrap()
    }

    fn brotli_encode(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = brotli::CompressorWriter::new(&mut out, 4096, 4, 20);
            enc.write_all(bytes).unwrap();
        }
        out
    }

    fn with_encoding(encoding: &str) -> Vec<(String, String)> {
        vec![
            ("Content-Type".to_string(), "text/plain".to_string()),
            ("Content-Encoding".to_string(), encoding.to_string()),
        ]
    }

    fn assert_same(headers: Vec<(String, String)>, raw: Option<&[u8]>, streamed: bool) {
        let meta = Some(("https://example.test/x", "POST"));
        let new = build_message_value(headers.clone(), raw, streamed, meta, None);
        let old = reference_build_message_value(headers.clone(), raw, streamed, meta, None);
        assert_eq!(new, old, "request message for {headers:?}");
        let new = build_message_value(headers.clone(), raw, streamed, None, Some(200));
        let old = reference_build_message_value(headers.clone(), raw, streamed, None, Some(200));
        assert_eq!(new, old, "response message for {headers:?}");
    }

    #[test]
    fn single_decode_message_matches_double_decode_reference() {
        let text = "{\"hello\":\"world\",\"n\":[1,2,3]}".repeat(40);
        let binary: Vec<u8> = (0..4096u32).map(|i| (i * 31 % 251) as u8).collect();
        let zero_9mib = vec![0u8; 9 * 1024 * 1024];
        let large_plain = vec![b'a'; MAX_BUFFERED_BODY + 10];

        for encoding in ["", "identity", " Identity ", "IDENTITY"] {
            assert_same(with_encoding(encoding), Some(text.as_bytes()), false);
            assert_same(with_encoding(encoding), Some(&binary), false);
            assert_same(with_encoding(encoding), Some(&[]), false);
        }
        assert_same(vec![], Some(text.as_bytes()), false);
        assert_same(vec![], None, false);
        assert_same(vec![], None, true);
        assert_same(vec![], Some(text.as_bytes()), true);
        assert_same(with_encoding("gzip"), None, false);

        assert_same(with_encoding("gzip"), Some(&gzip(text.as_bytes())), false);
        assert_same(with_encoding("GZIP "), Some(&gzip(&binary)), false);
        assert_same(with_encoding("gzip"), Some(&gzip(text.as_bytes())), true);
        assert_same(with_encoding("gzip"), Some(b"not gzip at all"), false);
        assert_same(
            with_encoding("deflate"),
            Some(&zlib(text.as_bytes())),
            false,
        );
        assert_same(with_encoding("deflate"), Some(b"garbage"), false);
        assert_same(
            with_encoding("br"),
            Some(&brotli_encode(text.as_bytes())),
            false,
        );
        assert_same(with_encoding("br"), Some(b"\x00\x01\x02 junk"), false);
        assert_same(
            with_encoding("zstd"),
            Some(&zstd::stream::encode_all(text.as_bytes(), 0).unwrap()),
            false,
        );
        assert_same(
            with_encoding("unknown-coding"),
            Some(text.as_bytes()),
            false,
        );
        assert_same(with_encoding("gzip, br"), Some(text.as_bytes()), false);

        // Wire body over the retention limit, with and without an encoding.
        assert_same(with_encoding(""), Some(&large_plain), false);
        assert_same(with_encoding("gzip"), Some(&large_plain), false);
        // Small wire body that decodes past the limit.
        assert_same(with_encoding("gzip"), Some(&gzip(&zero_9mib)), false);
        assert_same(with_encoding("br"), Some(&brotli_encode(&zero_9mib)), false);
    }
}
