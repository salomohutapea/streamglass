//! 1-to-1 port of `backend/sse.py` and `backend/service.py` SSE chunk decoding:
//! incremental byte framing preserving unchanged wire bytes exactly, bounded Brotli/zlib decoding,
//! opaque huge retry handling, injection rejection, and `EventTooLarge` recovery.

use std::io::Write;

use base64::Engine as _;
use brotli::DecompressorWriter as BrotliDecompressorWriter;
use flate2::write::{GzDecoder as GzWriteDecoder, ZlibDecoder as ZlibWriteDecoder};

use crate::models::{CoreError, MAX_EVENT, SseEvent};

pub const SSE_DECODE_STEP_LIMIT: usize = 64 * 1024;
const MAX_RETRY_VALUE: u64 = (1u64 << 53) - 1;

/// Parsed single SSE frame emitted by [`SseParser::feed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSseEvent {
    pub event: Option<String>,
    pub data: Option<String>,
    pub id: Option<String>,
    pub retry: Option<u64>,
    pub raw: String,
    pub raw_bytes: Vec<u8>,
    pub dispatch: bool,
}

impl ParsedSseEvent {
    /// Convert into a retained [`SseEvent`] (`service.py:1234-1236`).
    /// `rawBase64` is stored only when `raw` UTF-8 encoding differs from `raw_bytes`.
    pub fn to_sse_event(
        &self,
        sequence: u64,
        received_at: Option<f64>,
        gap_ms: Option<f64>,
        forwarded: Option<bool>,
        processed_at: Option<f64>,
        timing_deferred: Option<bool>,
    ) -> SseEvent {
        let raw_base64 = if self.raw.as_bytes() != self.raw_bytes.as_slice() {
            Some(base64::engine::general_purpose::STANDARD.encode(&self.raw_bytes))
        } else {
            None
        };
        SseEvent {
            event: self.event.clone(),
            data: self.data.clone(),
            id: self.id.clone(),
            retry: self.retry,
            raw: Some(self.raw.clone()),
            raw_base64,
            dispatch: Some(self.dispatch),
            sequence,
            received_at,
            gap_ms,
            forwarded,
            forwarded_at: None,
            processed_at,
            timing_deferred,
            extra: Default::default(),
        }
    }
}

/// Raised by [`SseParser::feed`] when an in-progress event exceeds `MAX_EVENT` (8 MiB).
/// Carries any completed events from the same chunk plus the unparsed raw tail (`sse.py:8-11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEventTooLarge {
    pub message: String,
    pub events: Vec<ParsedSseEvent>,
    pub raw: Vec<u8>,
}

impl std::fmt::Display for SseEventTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SseEventTooLarge {}

/// Incremental byte-level SSE parser matching `backend/sse.py:SSEParser`.
#[derive(Debug, Clone)]
pub struct SseParser {
    buffer: Vec<u8>,
    lines: Vec<Vec<u8>>,
    block: Vec<u8>,
    first: bool,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            lines: Vec::new(),
            block: Vec::new(),
            first: true,
        }
    }

    /// Number of unparsed partial bytes currently buffered inside the parser.
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.block.len() + self.buffer.len()
    }

    /// Drain buffered partial bytes when capture is paused mid-stream (`service.py:1151-1156`).
    pub fn drain_buffered_raw(&mut self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.block.len() + self.buffer.len());
        out.extend_from_slice(&self.block);
        out.extend_from_slice(&self.buffer);
        self.block.clear();
        self.buffer.clear();
        self.lines.clear();
        out
    }

    /// Feed a decoded chunk (and `end=true` on EOF) (`sse.py:21-77`).
    pub fn feed(
        &mut self,
        chunk: &[u8],
        end: bool,
    ) -> Result<Vec<ParsedSseEvent>, SseEventTooLarge> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut cursor = 0usize;

        while cursor < self.buffer.len() {
            let remaining = &self.buffer[cursor..];
            let next_pos = remaining.iter().position(|&b| b == b'\r' || b == b'\n');
            let Some(rel_index) = next_pos else {
                break;
            };
            if remaining[rel_index] == b'\r' && rel_index + 1 == remaining.len() && !end {
                break;
            }
            let width = if remaining[rel_index] == b'\r'
                && rel_index + 1 < remaining.len()
                && remaining[rel_index + 1] == b'\n'
            {
                2
            } else {
                1
            };

            let line_start = cursor;
            let line_end = cursor + rel_index;
            let next_cursor = line_end + width;
            self.block
                .extend_from_slice(&self.buffer[line_start..next_cursor]);
            cursor = next_cursor;

            if self.block.len() > MAX_EVENT {
                if cursor == self.buffer.len() {
                    self.buffer.clear();
                } else if cursor > 0 {
                    self.buffer.drain(..cursor);
                }
                let mut combined = Vec::with_capacity(self.block.len() + self.buffer.len());
                combined.extend_from_slice(&self.block);
                combined.extend_from_slice(&self.buffer);
                return Err(SseEventTooLarge {
                    message: "SSE event exceeds 8 MiB".to_string(),
                    events,
                    raw: combined,
                });
            }

            let mut line = &self.buffer[line_start..line_end];
            if self.first {
                if let Some(stripped) = line.strip_prefix(&[0xef, 0xbb, 0xbf]) {
                    line = stripped;
                }
                self.first = false;
            }

            if !line.is_empty() {
                self.lines.push(line.to_vec());
            } else {
                let mut event_type = "message".to_string();
                let mut event_id: Option<String> = None;
                let mut retry: Option<u64> = None;
                let mut data_lines: Vec<String> = Vec::new();

                for entry in &self.lines {
                    let (key_bytes, val_bytes) = match entry.iter().position(|&b| b == b':') {
                        Some(pos) => {
                            let v = &entry[pos + 1..];
                            let trimmed_v = if v.starts_with(b" ") { &v[1..] } else { v };
                            (&entry[..pos], trimmed_v)
                        }
                        None => (entry.as_slice(), &[][..]),
                    };
                    let key = String::from_utf8_lossy(key_bytes);
                    let text = String::from_utf8_lossy(val_bytes).into_owned();
                    match key.as_ref() {
                        "data" => data_lines.push(text),
                        "event" => {
                            event_type = if text.is_empty() {
                                "message".to_string()
                            } else {
                                text
                            };
                        }
                        "id" => {
                            if !text.contains('\0') {
                                event_id = Some(text);
                            }
                        }
                        "retry" => {
                            if text.is_ascii()
                                && !text.is_empty()
                                && text.bytes().all(|b| b.is_ascii_digit())
                            {
                                let digits = text.trim_start_matches('0');
                                let digits = if digits.is_empty() { "0" } else { digits };
                                if digits.len() <= 16
                                    && let Ok(parsed) = digits.parse::<u64>()
                                    && parsed <= MAX_RETRY_VALUE
                                {
                                    retry = Some(parsed);
                                }
                            }
                        }
                        _ => {}
                    }
                }

                let dispatch = !data_lines.is_empty();
                let data = data_lines.join("\n");
                let raw_bytes = std::mem::take(&mut self.block);
                let raw = String::from_utf8_lossy(&raw_bytes).into_owned();
                self.lines.clear();

                events.push(ParsedSseEvent {
                    event: Some(event_type),
                    data: Some(data),
                    id: event_id,
                    retry,
                    raw,
                    raw_bytes,
                    dispatch,
                });
            }
        }

        if cursor == self.buffer.len() {
            self.buffer.clear();
        } else if cursor > 0 {
            self.buffer.drain(..cursor);
        }

        if self.buffer.len() + self.block.len() > MAX_EVENT {
            let mut combined = Vec::with_capacity(self.block.len() + self.buffer.len());
            combined.extend_from_slice(&self.block);
            combined.extend_from_slice(&self.buffer);
            return Err(SseEventTooLarge {
                message: "SSE event exceeds 8 MiB".to_string(),
                events,
                raw: combined,
            });
        }

        if end && (!self.buffer.is_empty() || !self.block.is_empty()) {
            let mut combined = std::mem::take(&mut self.block);
            combined.extend_from_slice(&self.buffer);
            self.buffer.clear();
            self.lines.clear();
            let raw = String::from_utf8_lossy(&combined).into_owned();
            events.push(ParsedSseEvent {
                event: None,
                data: None,
                id: None,
                retry: None,
                raw,
                raw_bytes: combined,
                dispatch: false,
            });
        }

        Ok(events)
    }
}

/// Serialize an edited SSE event back onto the wire (`sse.py:80-97`).
pub fn serialize_sse_event(event: &SseEvent) -> Result<Vec<u8>, CoreError> {
    let event_type = event.event.as_deref().unwrap_or("message");
    let event_id = event.id.as_deref();
    let retry = event.retry.map(|r| r as i64);
    let data = event.data.as_deref().unwrap_or("");
    serialize_sse_fields(event_type, event_id, retry, data)
}

/// Serialize explicit SSE fields with injection and size validation (`sse.py:80-97`).
pub fn serialize_sse_fields(
    event_type: &str,
    event_id: Option<&str>,
    retry: Option<i64>,
    data: &str,
) -> Result<Vec<u8>, CoreError> {
    if event_type.contains('\r')
        || event_type.contains('\n')
        || event_id.is_some_and(|id| id.contains('\r') || id.contains('\n') || id.contains('\0'))
    {
        return Err(CoreError::Validation(
            "SSE type/id must be a single line".to_string(),
        ));
    }
    let mut out = format!("event: {event_type}\n");
    if let Some(id) = event_id {
        out.push_str(&format!("id: {id}\n"));
    }
    if let Some(r) = retry {
        if r < 0 {
            return Err(CoreError::Validation(
                "SSE retry must be nonnegative".to_string(),
            ));
        }
        out.push_str(&format!("retry: {r}\n"));
    }
    let normalized = data.replace("\r\n", "\n").replace('\r', "\n");
    for line in normalized.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    let bytes = out.into_bytes();
    if bytes.len() > MAX_EVENT {
        return Err(CoreError::Validation(
            "Edited SSE event exceeds 8 MiB".to_string(),
        ));
    }
    Ok(bytes)
}

/// Incremental SSE content-encoding decoder matching `service.py:1098-1180`.
/// Bounds each Brotli/zlib output step to `SSE_DECODE_STEP_LIMIT` (64 KiB).
pub enum SseStreamDecoder {
    Identity,
    Gzip(GzipStreamState),
    Deflate(DeflateStreamState),
    Brotli(BrotliStreamState),
}

pub struct GzipStreamState {
    writer: Option<GzWriteDecoder<ChunkStepSink>>,
    finished: bool,
}

pub struct DeflateStreamState {
    writer: Option<ZlibWriteDecoder<ChunkStepSink>>,
    finished: bool,
}

pub struct BrotliStreamState {
    writer: BrotliDecompressorWriter<ChunkStepSink>,
    finished: bool,
}

#[derive(Default)]
struct ChunkStepSink {
    steps: Vec<Vec<u8>>,
    sender: Option<tokio::sync::mpsc::Sender<SseDecodeOutput>>,
}

impl Write for ChunkStepSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(sender) = &self.sender {
            for chunk in buf.chunks(SSE_DECODE_STEP_LIMIT) {
                sender
                    .blocking_send(SseDecodeOutput::Chunk(chunk.to_vec()))
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "SSE decoder consumer closed",
                        )
                    })?;
            }
            return Ok(buf.len());
        }
        for chunk in buf.chunks(SSE_DECODE_STEP_LIMIT) {
            if let Some(last) = self.steps.last_mut()
                && last.len() < SSE_DECODE_STEP_LIMIT
            {
                let room = SSE_DECODE_STEP_LIMIT - last.len();
                let take = room.min(chunk.len());
                last.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    self.steps.push(chunk[take..].to_vec());
                }
            } else {
                self.steps.push(chunk.to_vec());
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl SseStreamDecoder {
    pub fn from_content_encoding(encoding: Option<&str>) -> Result<Self, CoreError> {
        Self::with_sink(encoding, ChunkStepSink::default())
    }

    fn with_sink(encoding: Option<&str>, sink: ChunkStepSink) -> Result<Self, CoreError> {
        let coding = encoding.unwrap_or("identity").trim().to_ascii_lowercase();
        match coding.as_str() {
            "" | "identity" => Ok(Self::Identity),
            "gzip" | "x-gzip" => Ok(Self::Gzip(GzipStreamState {
                writer: Some(GzWriteDecoder::new(sink)),
                finished: false,
            })),
            "deflate" => Ok(Self::Deflate(DeflateStreamState {
                writer: Some(ZlibWriteDecoder::new(sink)),
                finished: false,
            })),
            "br" => Ok(Self::Brotli(BrotliStreamState {
                writer: BrotliDecompressorWriter::new(sink, 4096),
                finished: false,
            })),
            _ => Err(CoreError::Validation(format!(
                "SSE content encoding '{coding}' is unsupported; request identity/gzip/deflate/br"
            ))),
        }
    }

    /// Decode one wire chunk into bounded output steps (each `<= 64 KiB`).
    pub fn decode_chunk(&mut self, data: &[u8], end: bool) -> Result<Vec<Vec<u8>>, CoreError> {
        match self {
            Self::Identity => {
                if data.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![data.to_vec()])
                }
            }
            Self::Gzip(state) => decode_gzip_steps(state, data, end),
            Self::Deflate(state) => decode_deflate_steps(state, data, end),
            Self::Brotli(state) => decode_brotli_steps(state, data, end),
        }
    }
}

/// Input to the bounded, backpressured SSE decoder worker.
pub struct SseDecodeInput {
    pub data: Vec<u8>,
    pub end: bool,
}

/// Decoder output. `InputComplete` marks the end of one submitted input chunk.
pub enum SseDecodeOutput {
    Chunk(Vec<u8>),
    InputComplete,
    Error(String),
}

/// Start a decoder on a blocking worker with bounded input and output queues.
/// Output capacity `4` lets single-step chunks emit both `Chunk` and `InputComplete`
/// without stalling the worker thread on every frame.
/// Dropping both channel handles stops a worker waiting on input or output.
pub fn bounded_sse_decoder(
    encoding: Option<&str>,
) -> Result<
    (
        tokio::sync::mpsc::Sender<SseDecodeInput>,
        tokio::sync::mpsc::Receiver<SseDecodeOutput>,
    ),
    CoreError,
> {
    let (output_tx, output_rx) = tokio::sync::mpsc::channel(4);
    let sink = ChunkStepSink {
        steps: Vec::new(),
        sender: Some(output_tx.clone()),
    };
    let mut decoder = SseStreamDecoder::with_sink(encoding, sink)?;
    let (input_tx, mut input_rx) = tokio::sync::mpsc::channel::<SseDecodeInput>(1);
    std::thread::Builder::new().spawn(move || {
        while let Some(input) = input_rx.blocking_recv() {
            let result = decoder.decode_chunk(&input.data, input.end);
            match result {
                Ok(steps) => {
                    for step in steps {
                        for chunk in step.chunks(SSE_DECODE_STEP_LIMIT) {
                            if output_tx
                                .blocking_send(SseDecodeOutput::Chunk(chunk.to_vec()))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    if output_tx
                        .blocking_send(SseDecodeOutput::InputComplete)
                        .is_err()
                        || input.end
                    {
                        return;
                    }
                }
                Err(error) => {
                    let _ = output_tx.blocking_send(SseDecodeOutput::Error(error.to_string()));
                    return;
                }
            }
        }
    })?;
    Ok((input_tx, output_rx))
}

fn decode_gzip_steps(
    state: &mut GzipStreamState,
    data: &[u8],
    end: bool,
) -> Result<Vec<Vec<u8>>, CoreError> {
    if state.finished {
        return Ok(Vec::new());
    }
    let Some(writer) = state.writer.as_mut() else {
        return Ok(Vec::new());
    };
    if !data.is_empty() {
        writer
            .write_all(data)
            .map_err(|e| CoreError::Validation(format!("Compressed SSE decode error: {e}")))?;
        writer
            .flush()
            .map_err(|e| CoreError::Validation(format!("Compressed SSE decode error: {e}")))?;
    }
    if end {
        let finished_writer = state.writer.take().unwrap();
        let mut sink = finished_writer
            .finish()
            .map_err(|e| CoreError::Validation(format!("Truncated compressed SSE stream: {e}")))?;
        state.finished = true;
        return Ok(std::mem::take(&mut sink.steps));
    }
    Ok(std::mem::take(&mut writer.get_mut().steps))
}

fn decode_deflate_steps(
    state: &mut DeflateStreamState,
    data: &[u8],
    end: bool,
) -> Result<Vec<Vec<u8>>, CoreError> {
    if state.finished {
        return Ok(Vec::new());
    }
    let Some(writer) = state.writer.as_mut() else {
        return Ok(Vec::new());
    };
    if !data.is_empty() {
        writer
            .write_all(data)
            .map_err(|e| CoreError::Validation(format!("Compressed SSE decode error: {e}")))?;
        writer
            .flush()
            .map_err(|e| CoreError::Validation(format!("Compressed SSE decode error: {e}")))?;
    }
    if end {
        let finished_writer = state.writer.take().unwrap();
        let mut sink = finished_writer
            .finish()
            .map_err(|e| CoreError::Validation(format!("Truncated compressed SSE stream: {e}")))?;
        state.finished = true;
        return Ok(std::mem::take(&mut sink.steps));
    }
    Ok(std::mem::take(&mut writer.get_mut().steps))
}

fn decode_brotli_steps(
    state: &mut BrotliStreamState,
    data: &[u8],
    end: bool,
) -> Result<Vec<Vec<u8>>, CoreError> {
    if !data.is_empty() && !state.finished {
        for chunk in data.chunks(1024) {
            state
                .writer
                .write_all(chunk)
                .map_err(|e| CoreError::Validation(format!("Compressed SSE decode error: {e}")))?;
        }
    }
    if end && !state.finished {
        state
            .writer
            .close()
            .map_err(|e| CoreError::Validation(format!("Truncated compressed SSE stream: {e}")))?;
        state.finished = true;
    }
    Ok(std::mem::take(&mut state.writer.get_mut().steps))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn split_utf8_crlf_and_multiple_events() {
        let mut parser = SseParser::new();
        let wire = "event: change\r\ndata: hé\r\ndata: two\r\n\r\ndata: next\n\n".as_bytes();
        let mut events = Vec::new();
        for &b in wire {
            events.extend(parser.feed(&[b], false).unwrap());
        }
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].data.as_deref(), Some("hé\ntwo"));
        assert_eq!(events[1].data.as_deref(), Some("next"));
        assert_eq!(events[0].event.as_deref(), Some("change"));
        let joined: Vec<u8> = events.iter().flat_map(|e| e.raw_bytes.clone()).collect();
        assert_eq!(joined, wire);
    }

    #[test]
    fn bom_comments_and_invalid_fields_preserve_wire() {
        let wire = [
            b"\xef\xbb\xbf: heartbeat\r\n\r\n".as_slice(),
            b"id: safe\r\nid: bad\x00id\r\nretry: -1\r\nretry: 250\r\n".as_slice(),
            b"data: payload\r\n\r\n".as_slice(),
        ]
        .concat();
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        for &b in &wire {
            events.extend(parser.feed(&[b], false).unwrap());
        }
        assert_eq!(events.len(), 2);
        assert!(!events[0].dispatch);
        assert!(events[1].dispatch);
        assert_eq!(events[1].id.as_deref(), Some("safe"));
        assert_eq!(events[1].retry, Some(250));
        assert_eq!(events[1].data.as_deref(), Some("payload"));
        let joined: Vec<u8> = events.iter().flat_map(|e| e.raw_bytes.clone()).collect();
        assert_eq!(joined, wire);
    }

    #[test]
    fn incomplete_final_line_and_eof_do_not_dispatch() {
        let wire = b"data: complete\n\ndata: unfinished\r";
        let events = SseParser::new().feed(wire, true).unwrap();
        assert_eq!(
            events.iter().map(|e| e.dispatch).collect::<Vec<_>>(),
            vec![true, false]
        );
        let joined: Vec<u8> = events.iter().flat_map(|e| e.raw_bytes.clone()).collect();
        assert_eq!(joined, wire);

        let eof = SseParser::new().feed(b"data: unfinished", true).unwrap();
        assert!(!eof[0].dispatch);
    }

    #[test]
    fn edit_roundtrip_and_injection_rejected() {
        let bytes = serialize_sse_fields("edited", Some("7"), Some(10), "a\nb").unwrap();
        let parsed = SseParser::new().feed(&bytes, false).unwrap();
        assert_eq!(parsed[0].event.as_deref(), Some("edited"));
        assert_eq!(parsed[0].data.as_deref(), Some("a\nb"));
        assert_eq!(parsed[0].id.as_deref(), Some("7"));
        assert_eq!(parsed[0].retry, Some(10));

        assert!(serialize_sse_fields("bad\ndata: injected", None, None, "x").is_err());
        assert!(serialize_sse_fields("msg", Some("bad\0id"), None, "x").is_err());
        assert!(serialize_sse_fields("msg", None, Some(-1), "x").is_err());
    }

    #[test]
    fn huge_retry_is_opaque_and_leading_zeros_work() {
        let mut wire = b"retry: ".to_vec();
        wire.extend(vec![b'9'; 10_000]);
        wire.extend_from_slice(b"\ndata: still delivered\n\n");
        let ev = &SseParser::new().feed(&wire, false).unwrap()[0];
        assert_eq!(ev.retry, None);
        assert_eq!(ev.data.as_deref(), Some("still delivered"));
        assert_eq!(ev.raw_bytes, wire);

        let mut wire2 = b"retry: ".to_vec();
        wire2.extend(vec![b'0'; 10_000]);
        wire2.extend_from_slice(b"10\ndata: ok\n\n");
        let ev2 = &SseParser::new().feed(&wire2, false).unwrap()[0];
        assert_eq!(ev2.retry, Some(10));
    }

    #[test]
    fn oversized_event_rejected_and_preserves_completed_events() {
        let huge = vec![b'x'; MAX_EVENT + 1];
        assert!(SseParser::new().feed(&huge, false).is_err());

        let mut wire = b"event: context\ndata: {}\n\n".to_vec();
        wire.extend_from_slice(b"data: ");
        wire.extend(vec![b'x'; MAX_EVENT + 1]);
        wire.extend_from_slice(b"\n\n");
        let err = SseParser::new().feed(&wire, false).unwrap_err();
        assert_eq!(err.events.len(), 1);
        let mut reconstructed: Vec<u8> = err
            .events
            .iter()
            .flat_map(|e| e.raw_bytes.clone())
            .collect();
        reconstructed.extend_from_slice(&err.raw);
        assert_eq!(reconstructed, wire);
    }

    #[test]
    fn brotli_sse_decoding_is_bounded_per_step() {
        let mut decoded = b"data: ".to_vec();
        decoded.extend(vec![b'x'; 512 * 1024]);
        decoded.extend_from_slice(b"\n\n");
        let mut wire = Vec::new();
        {
            let mut enc = brotli::CompressorWriter::new(&mut wire, 4096, 5, 22);
            enc.write_all(&decoded).unwrap();
        }
        let mut decoder = SseStreamDecoder::from_content_encoding(Some("br")).unwrap();
        let steps = decoder.decode_chunk(&wire, true).unwrap();
        let max_step = steps.iter().map(|s| s.len()).max().unwrap_or(0);
        assert!(max_step <= SSE_DECODE_STEP_LIMIT);
        let reassembled: Vec<u8> = steps.into_iter().flatten().collect();
        assert_eq!(reassembled, decoded);
    }
}
