//! Lossless JSON formatting for the read-only inspector (port of `frontend/src/json-viewer.mjs`
//! plus the `JsonViewer.tsx` large-body cache and Monaco size limits from `monaco-setup.ts`).
//!
//! The formatter re-indents the *lexical tokens* of the source text, so big integers
//! (`12345678901234567890`), exponent notation (`1E+400`) and float spellings (`1.50`) stay
//! byte-for-byte exact; nothing is parsed into `f64` and re-serialized.
//!
//! Offsets are UTF-8 byte offsets into the source string (the JS version used UTF-16 code
//! units); every returned range sits on a `char` boundary.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;

/// Bodies at or above this size are formatted off the UI thread and the last one is cached
/// (`JsonViewer.tsx`: `value.length < 256 * 1024`).
pub const LARGE_BODY_BYTES: usize = 256 * 1024;
/// Folding and bracket matching turn off above 2 MiB (`monaco-setup.ts`).
pub const FOLDING_LIMIT_BYTES: usize = 2 * 1024 * 1024;
/// Pretty formatting stops once the formatted text would pass 16 MiB; the body is then shown
/// as its raw (unformatted) text, so deep indentation cannot multiply a body's size in memory.
pub const MAX_FORMATTED_BYTES: usize = 16 * 1024 * 1024;
/// Above 8 MiB, skip JSON re-indentation and syntax highlighting so multi-dozen-MiB lazily loaded
/// bodies render immediately as plain text without allocating an indented copy.
pub const PLAIN_TEXT_LIMIT_BYTES: usize = 8 * 1024 * 1024;
/// `jsonPage`: at most this many characters per page …
pub const PAGE_CHARS: usize = 65_536;
/// … or this many lines.
pub const PAGE_LINES: usize = 200;
/// `findMatches` default cap.
pub const FIND_LIMIT: usize = 5_000;
/// Nesting deeper than this is not indented further (`Math.min(depth, 100)`).
pub const MAX_INDENT_DEPTH: usize = 100;
/// Placeholder for an empty body.
pub const NO_BODY: &str = "No body";
/// Placeholder for a body that was streamed and not retained (`JsonViewer.tsx:20`).
pub const BODY_UNAVAILABLE: &str = "Body streamed to the client and not retained.";

/// Result of [`prepare_json`]: display text and whether it was valid JSON.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PreparedJson {
    pub text: String,
    pub is_json: bool,
}

impl PreparedJson {
    fn plain(text: &str) -> Self {
        Self {
            text: text.to_string(),
            is_json: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Lexer (the `tokenPattern` regex)
// ---------------------------------------------------------------------------

/// `"(?:[^"\\]|\\[\s\S])*"|-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?|true|false|null|[{}\[\],:]`
/// applied with a global regex: positions where nothing matches are skipped one char at a time.
struct Tokens<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Tokens<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0 }
    }
}

fn match_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some(i + 1),
            b'\\' => {
                if i + 1 >= bytes.len() {
                    return None;
                }
                // `\\[\s\S]`: any following char; skip a whole UTF-8 sequence.
                i += 1;
                i += utf8_len(bytes[i]);
            }
            _ => i += 1,
        }
    }
    None
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        _ => 1,
    }
}

fn digits(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i
}

fn match_number(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    match bytes.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i = digits(bytes, i + 1),
        _ => return None,
    }
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i = digits(bytes, i + 1);
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(bytes.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if bytes.get(j).is_some_and(u8::is_ascii_digit) {
            i = digits(bytes, j);
        }
    }
    Some(i)
}

fn match_token(bytes: &[u8], i: usize) -> Option<usize> {
    match bytes[i] {
        b'"' => match_string(bytes, i),
        b'-' | b'0'..=b'9' => match_number(bytes, i),
        b't' if bytes[i..].starts_with(b"true") => Some(i + 4),
        b'f' if bytes[i..].starts_with(b"false") => Some(i + 5),
        b'n' if bytes[i..].starts_with(b"null") => Some(i + 4),
        b'{' | b'}' | b'[' | b']' | b',' | b':' => Some(i + 1),
        _ => None,
    }
}

impl Iterator for Tokens<'_> {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Range<usize>> {
        let bytes = self.text.as_bytes();
        while self.pos < bytes.len() {
            let start = self.pos;
            if let Some(end) = match_token(bytes, start) {
                self.pos = end;
                return Some(start..end);
            }
            self.pos += utf8_len(bytes[start]);
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Validation (`JSON.parse`, without a recursion limit)
// ---------------------------------------------------------------------------

fn skip_ws(bytes: &[u8], i: &mut usize) {
    while matches!(bytes.get(*i), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        *i += 1;
    }
}

fn parse_string(bytes: &[u8], i: &mut usize) -> bool {
    if bytes.get(*i) != Some(&b'"') {
        return false;
    }
    *i += 1;
    loop {
        match bytes.get(*i) {
            None => return false,
            Some(b'"') => {
                *i += 1;
                return true;
            }
            Some(b'\\') => {
                *i += 1;
                match bytes.get(*i) {
                    Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => *i += 1,
                    Some(b'u') => {
                        if bytes.len() < *i + 5
                            || !bytes[*i + 1..*i + 5].iter().all(u8::is_ascii_hexdigit)
                        {
                            return false;
                        }
                        *i += 5;
                    }
                    _ => return false,
                }
            }
            Some(c) if *c < 0x20 => return false,
            Some(_) => *i += 1,
        }
    }
}

fn parse_scalar(bytes: &[u8], i: &mut usize) -> bool {
    match bytes.get(*i) {
        Some(b'"') => parse_string(bytes, i),
        Some(b't') if bytes[*i..].starts_with(b"true") => {
            *i += 4;
            true
        }
        Some(b'f') if bytes[*i..].starts_with(b"false") => {
            *i += 5;
            true
        }
        Some(b'n') if bytes[*i..].starts_with(b"null") => {
            *i += 4;
            true
        }
        Some(b'-' | b'0'..=b'9') => match match_number(bytes, *i) {
            // `JSON.parse` rejects `1.` / `1e`; `match_number` stops before them, and the
            // caller then sees an unexpected byte.
            Some(end) => {
                *i = end;
                true
            }
            None => false,
        },
        _ => false,
    }
}

/// Strict ECMAScript `JSON.parse` grammar check, iterative so deep nesting cannot overflow.
#[must_use]
pub fn is_valid_json(text: &str) -> bool {
    #[derive(Clone, Copy, PartialEq)]
    enum Ctx {
        Array,
        Object,
    }
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<Ctx> = Vec::new();
    'value: loop {
        skip_ws(bytes, &mut i);
        match bytes.get(i) {
            Some(b'{') => {
                i += 1;
                skip_ws(bytes, &mut i);
                if bytes.get(i) == Some(&b'}') {
                    i += 1;
                } else {
                    if !parse_string(bytes, &mut i) {
                        return false;
                    }
                    skip_ws(bytes, &mut i);
                    if bytes.get(i) != Some(&b':') {
                        return false;
                    }
                    i += 1;
                    stack.push(Ctx::Object);
                    continue 'value;
                }
            }
            Some(b'[') => {
                i += 1;
                skip_ws(bytes, &mut i);
                if bytes.get(i) == Some(&b']') {
                    i += 1;
                } else {
                    stack.push(Ctx::Array);
                    continue 'value;
                }
            }
            _ => {
                if !parse_scalar(bytes, &mut i) {
                    return false;
                }
            }
        }
        // A value just completed: close containers or continue after a comma.
        loop {
            skip_ws(bytes, &mut i);
            match stack.last().copied() {
                None => return i == bytes.len(),
                Some(Ctx::Array) => match bytes.get(i) {
                    Some(b',') => {
                        i += 1;
                        continue 'value;
                    }
                    Some(b']') => {
                        i += 1;
                        stack.pop();
                    }
                    _ => return false,
                },
                Some(Ctx::Object) => match bytes.get(i) {
                    Some(b',') => {
                        i += 1;
                        skip_ws(bytes, &mut i);
                        if !parse_string(bytes, &mut i) {
                            return false;
                        }
                        skip_ws(bytes, &mut i);
                        if bytes.get(i) != Some(&b':') {
                            return false;
                        }
                        i += 1;
                        continue 'value;
                    }
                    Some(b'}') => {
                        i += 1;
                        stack.pop();
                    }
                    _ => return false,
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// prepareJson
// ---------------------------------------------------------------------------

fn push_indent(out: &mut String, depth: i64) {
    out.push('\n');
    let depth = depth.clamp(0, MAX_INDENT_DEPTH as i64) as usize;
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// `prepareJson(string)`: pretty-print valid JSON with 2-space indent, keeping every token's
/// exact source text; invalid JSON is returned unchanged with `is_json: false`, and an empty
/// string becomes [`NO_BODY`].
/// Valid JSON whose formatted text would exceed [`MAX_FORMATTED_BYTES`] is returned as its raw
/// source text (still `is_json: true`); formatting stops as soon as the limit is passed.
#[must_use]
pub fn prepare_json(text: &str) -> PreparedJson {
    prepare_json_limited(text, MAX_FORMATTED_BYTES)
}

fn prepare_json_limited(text: &str, max_formatted: usize) -> PreparedJson {
    if text.is_empty() {
        return PreparedJson::plain(NO_BODY);
    }
    if !is_valid_json(text) {
        return PreparedJson::plain(text);
    }
    let raw = || PreparedJson {
        text: text.to_string(),
        is_json: true,
    };
    let mut out = String::with_capacity((text.len() + text.len() / 4).min(max_formatted));
    let mut depth: i64 = 0;
    let mut previous: &str = "";
    for range in Tokens::new(text) {
        let token = &text[range];
        if token == "}" || token == "]" {
            depth -= 1;
            if previous != "{" && previous != "[" {
                push_indent(&mut out, depth);
            }
        } else if previous == "{" || previous == "[" || previous == "," {
            push_indent(&mut out, depth);
        }
        out.push_str(token);
        if token == ":" {
            out.push(' ');
        }
        if token == "{" || token == "[" {
            depth += 1;
        }
        previous = token;
        if out.len() > max_formatted {
            return raw();
        }
    }
    PreparedJson {
        text: out,
        is_json: true,
    }
}

/// `prepareJson(value)` for non-string values (`JSON.stringify` first). A JSON string value
/// is treated as the body text itself, like the JS `typeof value === 'string'` branch.
#[must_use]
pub fn prepare_json_value(value: &Value) -> PreparedJson {
    match value {
        Value::String(text) => prepare_json(text),
        other => match serde_json::to_string(other) {
            Ok(text) => prepare_json(&text),
            Err(_) => PreparedJson::plain(&other.to_string()),
        },
    }
}

/// `undefined` bodies show [`NO_BODY`].
#[must_use]
pub fn prepare_optional(text: Option<&str>) -> PreparedJson {
    text.map(prepare_json)
        .unwrap_or_else(|| PreparedJson::plain(NO_BODY))
}

static LAST_LARGE: Mutex<Option<(Arc<str>, Arc<PreparedJson>)>> = Mutex::new(None);

/// `prepareCached`: bodies of [`LARGE_BODY_BYTES`] or more keep the last formatted result,
/// so switching inspector tabs away and back skips re-formatting. One entry bounds memory.
/// Safe to call from a background thread.
#[must_use]
pub fn prepare_cached(text: &str) -> Arc<PreparedJson> {
    if text.len() < LARGE_BODY_BYTES {
        return Arc::new(prepare_json(text));
    }
    if let Some((source, prepared)) = LAST_LARGE.lock().as_ref()
        && source.as_ref() == text
    {
        return prepared.clone();
    }
    let prepared = Arc::new(prepare_json(text));
    *LAST_LARGE.lock() = Some((Arc::from(text), prepared.clone()));
    prepared
}

/// Whether [`prepare_cached`] would hit the cache or format synchronously cheaply.
#[must_use]
pub fn needs_background_format(text: &str) -> bool {
    if text.len() < LARGE_BODY_BYTES {
        return false;
    }
    !LAST_LARGE
        .lock()
        .as_ref()
        .is_some_and(|(source, _)| source.as_ref() == text)
}

/// The viewer document for a body (`JsonViewer` `document` memo).
#[must_use]
pub fn viewer_document(
    text: Option<&str>,
    unavailable: bool,
    preserve_formatting: bool,
) -> PreparedJson {
    viewer_document_with_preview(text, None, unavailable, preserve_formatting)
}

/// The viewer document for a body with an optional bounded `preview`.
///
/// - When `unavailable` is `true` and a non-empty `preview` exists, formats the preview as JSON
///   only if it parses as valid JSON; otherwise renders raw preview text.
/// - When `unavailable` is `true` with no preview, returns [`BODY_UNAVAILABLE`].
/// - When `unavailable` is `false` and `text` is empty but a `preview` exists (e.g. a spilled
///   body stored on disk before lazy loading), renders the preview immediately.
/// - Above [`PLAIN_TEXT_LIMIT_BYTES`], skips JSON pretty-printing to keep huge bodies responsive.
#[must_use]
pub fn viewer_document_with_preview(
    text: Option<&str>,
    preview: Option<&str>,
    unavailable: bool,
    preserve_formatting: bool,
) -> PreparedJson {
    let preview = preview.filter(|p| !p.is_empty());
    if unavailable {
        let Some(preview) = preview else {
            return PreparedJson::plain(BODY_UNAVAILABLE);
        };
        let prepared = (*prepare_cached(preview)).clone();
        return if preserve_formatting {
            PreparedJson {
                text: preview.to_string(),
                is_json: prepared.is_json,
            }
        } else {
            prepared
        };
    }
    let effective = match text {
        Some("") if preview.is_some() => preview,
        None if preview.is_some() => preview,
        other => other,
    };
    if let Some(raw) = effective
        && raw.len() > PLAIN_TEXT_LIMIT_BYTES
    {
        return PreparedJson::plain(raw);
    }
    let prepared = match effective {
        Some(text) => (*prepare_cached(text)).clone(),
        None => PreparedJson::plain(NO_BODY),
    };
    match effective {
        Some(text) if preserve_formatting => PreparedJson {
            text: text.to_string(),
            is_json: prepared.is_json,
        },
        _ => prepared,
    }
}

// ---------------------------------------------------------------------------
// Language detection
// ---------------------------------------------------------------------------

/// Highlighter language for a body: `json` when it parsed, else by media type
/// (`javascript`, `html`, `css`), else `plaintext`.
#[must_use]
pub fn language_for(content_type: Option<&str>, is_json: bool) -> &'static str {
    if is_json {
        return "json";
    }
    let media = content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media.contains("javascript") || media.contains("ecmascript") {
        "javascript"
    } else if media == "text/html" || media == "application/xhtml+xml" {
        "html"
    } else if media == "text/css" {
        "css"
    } else {
        "plaintext"
    }
}

// ---------------------------------------------------------------------------
// Paging, highlighting, containers, folding, find
// ---------------------------------------------------------------------------

/// One `jsonPage` slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonPage {
    pub start: usize,
    pub end: usize,
    pub has_next: bool,
}

impl JsonPage {
    /// Returns the slice of `source` covered by this page.
    ///
    /// # Panics
    ///
    /// Panics if `self.start..self.end` is out of bounds or not on UTF-8 char boundaries of
    /// `source`.
    #[must_use]
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.start..self.end]
    }
}

fn floor_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// `jsonPage(text, start)`: up to [`PAGE_CHARS`] bytes or [`PAGE_LINES`] newlines.
#[must_use]
pub fn json_page(text: &str, start: usize) -> JsonPage {
    let start = floor_boundary(text, start);
    let limit = floor_boundary(text, start.saturating_add(PAGE_CHARS));
    let bytes = text.as_bytes();
    let mut end = start;
    let mut newlines = 0;
    while end < limit {
        let byte = bytes[end];
        end += 1;
        if byte == b'\n' {
            newlines += 1;
            if newlines == PAGE_LINES {
                break;
            }
        }
    }
    let end = floor_boundary(text, end);
    JsonPage {
        start,
        end,
        has_next: end < text.len(),
    }
}

/// Token kinds used for highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Property,
    String,
    Boolean,
    Null,
    Number,
    Punctuation,
}

/// `jsonHighlights(text, start, end)`: byte ranges in `start..end` with their kind.
///
/// Out-of-bounds or mid-codepoint `start`/`end` offsets are clamped down to valid UTF-8 `char`
/// boundaries (with `end >= start`).
#[must_use]
pub fn json_highlights(text: &str, start: usize, end: usize) -> Vec<(Range<usize>, TokenKind)> {
    let start = floor_boundary(text, start);
    let end = floor_boundary(text, end).max(start);
    let mut tokens = Vec::new();
    let mut position = start;
    for range in Tokens::new(text) {
        if range.start >= end {
            break;
        }
        if range.end <= start {
            continue;
        }
        let token_start = start.max(range.start);
        if token_start > position {
            tokens.push((position..token_start, TokenKind::Plain));
        }
        let token = &text[range.clone()];
        let kind = if token.starts_with('"') {
            let after = text[range.end..].trim_start();
            if after.starts_with(':') {
                TokenKind::Property
            } else {
                TokenKind::String
            }
        } else if token == "true" || token == "false" {
            TokenKind::Boolean
        } else if token == "null" {
            TokenKind::Null
        } else if token.starts_with('-') || token.as_bytes()[0].is_ascii_digit() {
            TokenKind::Number
        } else {
            TokenKind::Punctuation
        };
        position = range.end.min(end);
        tokens.push((token_start..position, kind));
    }
    if position < end {
        tokens.push((position..end, TokenKind::Plain));
    }
    tokens
}

/// Container kind for folding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerKind {
    Object,
    Array,
}

/// `{ start, end, kind }`: byte range of a `{…}` / `[…]` container in the source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonContainer {
    pub start: usize,
    pub end: usize,
    pub kind: ContainerKind,
}

/// `jsonContainers(text)`: closed containers in source order (offsets are never re-serialized).
#[must_use]
pub fn json_containers(text: &str) -> Vec<JsonContainer> {
    let mut stack: Vec<usize> = Vec::new();
    let mut ranges: Vec<JsonContainer> = Vec::new();
    for range in Tokens::new(text) {
        match &text[range.clone()] {
            "{" | "[" => {
                let kind = if &text[range.clone()] == "{" {
                    ContainerKind::Object
                } else {
                    ContainerKind::Array
                };
                stack.push(ranges.len());
                ranges.push(JsonContainer {
                    start: range.start,
                    end: 0,
                    kind,
                });
            }
            "}" | "]" => {
                if let Some(index) = stack.pop() {
                    ranges[index].end = range.start + 1;
                }
            }
            _ => {}
        }
    }
    ranges.retain(|r| r.end > r.start);
    ranges
}

/// A container visible after folding, with its offset in the folded text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibleContainer {
    pub container: JsonContainer,
    pub display_start: usize,
}

/// `foldJson(text, ranges, collapsed)`: collapsed containers render as `{ … }` / `[ … ]`.
#[must_use]
pub fn fold_json(
    text: &str,
    ranges: &[JsonContainer],
    collapsed: &HashSet<usize>,
) -> (String, Vec<VisibleContainer>) {
    let mut out = String::with_capacity(text.len());
    let mut visible = Vec::new();
    let mut position = 0usize;
    for range in ranges {
        if range.start < position
            || range.start >= range.end
            || range.end > text.len()
            || !text.is_char_boundary(range.start)
            || !text.is_char_boundary(range.start + 1)
            || !text.is_char_boundary(range.end - 1)
            || !text.is_char_boundary(range.end)
        {
            continue;
        }
        out.push_str(&text[position..range.start]);
        visible.push(VisibleContainer {
            container: *range,
            display_start: out.len(),
        });
        let folded = collapsed.contains(&range.start);
        out.push_str(&text[range.start..range.start + 1]);
        if folded {
            out.push_str(" … ");
            out.push_str(&text[range.end - 1..range.end]);
            position = range.end;
        } else {
            position = range.start + 1;
        }
    }
    out.push_str(&text[position..]);
    (out, visible)
}

/// `replaceJsonContainer`: validates `replacement` and splices it in, preserving every other
/// lexeme. Used only by the separate breakpoint editor windows, never by the inspector.
pub fn replace_json_container(
    text: &str,
    range: &JsonContainer,
    replacement: &str,
) -> Result<String, String> {
    if replacement.trim().is_empty() {
        return Err("Enter a JSON value to replace this container.".into());
    }
    if !is_valid_json(replacement) {
        return Err("Unexpected token in JSON".into());
    }
    if range.start > range.end
        || range.end > text.len()
        || !text.is_char_boundary(range.start)
        || !text.is_char_boundary(range.end)
    {
        return Err("Invalid container range.".into());
    }
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(&text[..range.start]);
    out.push_str(replacement);
    out.push_str(&text[range.end..]);
    Ok(out)
}

/// `findMatches(text, query, limit)`: case-insensitive, non-overlapping byte ranges.
#[must_use]
pub fn find_matches(text: &str, query: &str, limit: usize) -> Vec<Range<usize>> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle = query.to_lowercase();
    let mut lower = String::with_capacity(text.len());
    // For each byte of `lower`, the byte offset of the source char it came from.
    let mut origin: Vec<usize> = Vec::with_capacity(text.len() + 1);
    for (offset, ch) in text.char_indices() {
        for lowered in ch.to_lowercase() {
            let before = lower.len();
            lower.push(lowered);
            origin.extend(std::iter::repeat_n(offset, lower.len() - before));
        }
    }
    origin.push(text.len());
    let source_end = |lower_index: usize| -> usize {
        // End offset: the start of the next source char (or the text end).
        let start = origin[lower_index.min(origin.len() - 1)];
        if lower_index >= lower.len() {
            return text.len();
        }
        if lower_index > 0 && origin[lower_index - 1] == start {
            // Ends inside a multi-char lowercase expansion: include the whole source char.
            return start + text[start..].chars().next().map_or(0, char::len_utf8);
        }
        start
    };
    lower
        .match_indices(&needle)
        .take(limit)
        .map(|(index, matched)| origin[index]..source_end(index + matched.len()))
        .collect()
}

/// `pageStartsFor(text, offset)`: page starts up to the page containing `offset`.
#[must_use]
pub fn page_starts_for(text: &str, offset: usize) -> Vec<usize> {
    let mut starts = vec![0];
    let mut page = json_page(text, 0);
    while page.end <= offset && page.has_next {
        starts.push(page.end);
        page = json_page(text, page.end);
    }
    starts
}

/// Find-highlight state of a token part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchState {
    None,
    Match,
    Active,
}

/// `splitByMatches(token, tokenStart, matches, activeIndex)`.
#[must_use]
pub fn split_by_matches(
    token: &str,
    token_start: usize,
    matches: &[Range<usize>],
    active_index: Option<usize>,
) -> Vec<(String, MatchState)> {
    let mut parts = Vec::new();
    let token_end = token_start.saturating_add(token.len());
    let mut cursor = token_start;
    for (i, m) in matches.iter().enumerate() {
        if m.end <= token_start {
            continue;
        }
        if m.start >= token_end {
            break;
        }
        let from = token_start + floor_boundary(token, m.start.max(token_start) - token_start);
        let to = token_start + floor_boundary(token, m.end.min(token_end) - token_start);
        if to <= from || from < cursor {
            continue;
        }
        if from > cursor {
            parts.push((
                token[cursor - token_start..from - token_start].to_string(),
                MatchState::None,
            ));
        }
        let state = if Some(i) == active_index {
            MatchState::Active
        } else {
            MatchState::Match
        };
        parts.push((
            token[from - token_start..to - token_start].to_string(),
            state,
        ));
        cursor = to;
    }
    if cursor < token_end {
        parts.push((token[cursor - token_start..].to_string(), MatchState::None));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_big_integers_and_float_spelling_exact() {
        let source = r#"{"id":12345678901234567890123,"price":1.50,"exp":1E+400,"neg":-0.0e-7}"#;
        let prepared = prepare_json(source);
        assert!(prepared.is_json);
        assert_eq!(
            prepared.text,
            "{\n  \"id\": 12345678901234567890123,\n  \"price\": 1.50,\n  \"exp\": 1E+400,\n  \"neg\": -0.0e-7\n}"
        );
    }

    #[test]
    fn formats_nested_and_empty_containers_like_the_js_viewer() {
        let prepared = prepare_json(r#"{"a":[1,{"b":null}],"e":{},"f":[],"s":"x:y,{z}"}"#);
        assert_eq!(
            prepared.text,
            "{\n  \"a\": [\n    1,\n    {\n      \"b\": null\n    }\n  ],\n  \"e\": {},\n  \"f\": [],\n  \"s\": \"x:y,{z}\"\n}"
        );
        assert_eq!(prepare_json("  42 ").text, "42");
        assert_eq!(prepare_json(r#""a\"b""#).text, r#""a\"b""#);
    }

    #[test]
    fn invalid_or_empty_input_passes_through() {
        assert_eq!(prepare_json(""), PreparedJson::plain(NO_BODY));
        assert_eq!(prepare_json("   "), PreparedJson::plain("   "));
        assert_eq!(prepare_json("{bad json"), PreparedJson::plain("{bad json"));
        assert_eq!(prepare_json("[1,]"), PreparedJson::plain("[1,]"));
        assert_eq!(prepare_json("01"), PreparedJson::plain("01"));
        assert_eq!(prepare_json("1."), PreparedJson::plain("1."));
        assert_eq!(
            prepare_json("\"tab\there\""),
            PreparedJson::plain("\"tab\there\"")
        );
        assert!(prepare_json(r#""é\n""#).is_json);
        assert!(!prepare_json(r#""\x""#).is_json);
        assert_eq!(prepare_optional(None).text, NO_BODY);
    }

    #[test]
    fn validates_deep_nesting_without_recursion_and_caps_indent() {
        let depth = 5_000;
        let source = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(is_valid_json(&source));
        let prepared = prepare_json(&source);
        assert!(prepared.is_json);
        let widest = prepared
            .text
            .lines()
            .map(|line| line.len() - line.trim_start().len())
            .max()
            .unwrap();
        assert_eq!(widest, MAX_INDENT_DEPTH * 2);
        assert!(!is_valid_json(&"[".repeat(depth)));
    }

    #[test]
    fn formatted_output_over_the_limit_falls_back_to_raw_text() {
        let source = r#"{"a":[1,2,{"b":[3,4]}],"c":"d"}"#;
        let formatted = prepare_json(source);
        assert!(formatted.text.contains('\n'));
        // Same input with a limit below its formatted size stays raw but is still JSON.
        let limited = prepare_json_limited(source, formatted.text.len() - 1);
        assert_eq!(limited.text, source);
        assert!(limited.is_json);
        // Exactly at the limit still formats.
        assert_eq!(
            prepare_json_limited(source, formatted.text.len()).text,
            formatted.text
        );
        // Invalid input and empty input are unaffected by the limit.
        assert_eq!(prepare_json_limited("{bad", 1), PreparedJson::plain("{bad"));
        assert_eq!(prepare_json_limited("", 1).text, NO_BODY);

        // Deep nesting multiplies size through indentation: 60k levels of `[` would need far
        // more than the limit (each line indents up to MAX_INDENT_DEPTH levels).
        let depth = 60_000;
        let deep = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let prepared = prepare_json_limited(&deep, 1024 * 1024);
        assert_eq!(prepared.text, deep);
        assert!(prepared.is_json);
    }

    #[test]
    fn value_and_unavailable_documents() {
        let logs = serde_json::json!([{"level":"log","args":["hi"]}]);
        let prepared = prepare_json_value(&logs);
        assert!(prepared.is_json);
        assert!(prepared.text.starts_with("[\n  {\n    \"level\": \"log\""));
        assert_eq!(
            prepare_json_value(&Value::String("{\"a\":1}".into())).text,
            "{\n  \"a\": 1\n}"
        );
        assert_eq!(
            viewer_document(Some("{}"), true, false).text,
            BODY_UNAVAILABLE
        );
        let kept = viewer_document(Some("{ \"a\" : 1 }"), false, true);
        assert!(kept.is_json);
        assert_eq!(kept.text, "{ \"a\" : 1 }");
    }

    #[test]
    fn large_bodies_are_cached_once() {
        let mut body = String::from("[");
        while body.len() < LARGE_BODY_BYTES + 10 {
            body.push_str("123456789012345678901234567890,");
        }
        body.push_str("0]");
        assert!(needs_background_format(&body));
        let first = prepare_cached(&body);
        assert!(!needs_background_format(&body));
        let second = prepare_cached(&body);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.is_json);
        assert!(first.text.contains("\n  123456789012345678901234567890,"));
        assert!(!needs_background_format("{}"));
    }

    #[test]
    fn language_detection_by_mime() {
        assert_eq!(
            language_for(Some("application/json; charset=utf-8"), true),
            "json"
        );
        assert_eq!(language_for(Some("application/json"), false), "plaintext");
        assert_eq!(
            language_for(Some("application/javascript"), false),
            "javascript"
        );
        assert_eq!(
            language_for(Some("text/javascript; charset=utf-8"), false),
            "javascript"
        );
        assert_eq!(language_for(Some("TEXT/HTML"), false), "html");
        assert_eq!(language_for(Some("text/css"), false), "css");
        assert_eq!(language_for(Some("text/plain"), false), "plaintext");
        assert_eq!(language_for(None, false), "plaintext");
    }

    #[test]
    fn pages_split_on_lines_and_char_boundaries() {
        let text = "a\n".repeat(450);
        let first = json_page(&text, 0);
        assert_eq!(first.end, 400);
        assert!(first.has_next);
        assert_eq!(page_starts_for(&text, 850), vec![0, 400, 800]);
        let wide = "é".repeat(PAGE_CHARS);
        let page = json_page(&wide, 0);
        assert!(wide.is_char_boundary(page.end));
        assert!(page.end <= PAGE_CHARS);
    }

    #[test]
    fn highlights_classify_tokens() {
        let text = r#"{"k": "v", "n": -1.5e3, "b": true, "z": null}"#;
        let spans = json_highlights(text, 0, text.len());
        let kinds: Vec<(&str, TokenKind)> = spans
            .iter()
            .filter(|(_, kind)| *kind != TokenKind::Plain)
            .map(|(range, kind)| (&text[range.clone()], *kind))
            .collect();
        assert!(kinds.contains(&("\"k\"", TokenKind::Property)));
        assert!(kinds.contains(&("\"v\"", TokenKind::String)));
        assert!(kinds.contains(&("-1.5e3", TokenKind::Number)));
        assert!(kinds.contains(&("true", TokenKind::Boolean)));
        assert!(kinds.contains(&("null", TokenKind::Null)));
        // A window that starts inside a string token clips it.
        let clipped = json_highlights(text, 2, 5);
        assert_eq!(
            clipped,
            vec![(2..4, TokenKind::Property), (4..5, TokenKind::Punctuation)]
        );
    }

    #[test]
    fn containers_and_folding() {
        let text = r#"{"a":[1,2],"b":{"c":3}}"#;
        let ranges = json_containers(text);
        assert_eq!(ranges.len(), 3);
        assert_eq!(
            ranges[0],
            JsonContainer {
                start: 0,
                end: text.len(),
                kind: ContainerKind::Object
            }
        );
        assert_eq!(&text[ranges[1].start..ranges[1].end], "[1,2]");
        let collapsed: HashSet<usize> = [ranges[1].start].into_iter().collect();
        let (folded, visible) = fold_json(text, &ranges, &collapsed);
        assert_eq!(folded, r#"{"a":[ … ],"b":{"c":3}}"#);
        assert_eq!(visible.len(), 3);
        assert_eq!(visible[1].display_start, 5);
        let replaced = replace_json_container(text, &ranges[1], "[9007199254740993]").unwrap();
        assert_eq!(replaced, r#"{"a":[9007199254740993],"b":{"c":3}}"#);
        assert!(replace_json_container(text, &ranges[1], "  ").is_err());
        assert!(replace_json_container(text, &ranges[1], "[1,").is_err());
    }

    #[test]
    fn find_is_case_insensitive_and_bounded() {
        let text = "Alpha alpha ALPHA ÉCOLE école";
        assert_eq!(
            find_matches(text, "alpha", FIND_LIMIT),
            vec![0..5, 6..11, 12..17]
        );
        assert_eq!(find_matches(text, "alpha", 2).len(), 2);
        let accents = find_matches(text, "école", FIND_LIMIT);
        assert_eq!(accents.len(), 2);
        assert_eq!(&text[accents[0].clone()], "ÉCOLE");
        assert!(find_matches(text, "", FIND_LIMIT).is_empty());
        assert_eq!(find_matches("aaaa", "aa", FIND_LIMIT), vec![0..2, 2..4]);
    }

    #[test]
    fn split_by_matches_marks_active() {
        let parts = split_by_matches("hello world", 10, &[12..14, 16..18], Some(1));
        assert_eq!(
            parts,
            vec![
                ("he".to_string(), MatchState::None),
                ("ll".to_string(), MatchState::Match),
                ("o ".to_string(), MatchState::None),
                ("wo".to_string(), MatchState::Active),
                ("rld".to_string(), MatchState::None),
            ]
        );
    }

    #[test]
    fn viewer_document_shows_preview_when_unavailable_or_spilled() {
        // Unavailable with valid JSON preview -> pretty-printed JSON.
        let valid_preview = viewer_document_with_preview(None, Some(r#"{"a":1}"#), true, false);
        assert!(valid_preview.is_json);
        assert_eq!(valid_preview.text, "{\n  \"a\": 1\n}");

        // Unavailable with truncated (unparseable) JSON preview -> raw text, not placeholder.
        let truncated_preview =
            viewer_document_with_preview(Some(""), Some(r#"{"items":[1,2,3"#), true, false);
        assert!(!truncated_preview.is_json);
        assert_eq!(truncated_preview.text, r#"{"items":[1,2,3"#);

        // Unavailable with no preview -> placeholder.
        let no_preview = viewer_document_with_preview(Some(""), None, true, false);
        assert!(!no_preview.is_json);
        assert_eq!(no_preview.text, BODY_UNAVAILABLE);

        // Spilled body (bodyStored: true, unavailable: false, empty body, preview present) -> preview.
        let spilled_preview =
            viewer_document_with_preview(Some(""), Some(r#"{"spilled":true"#), false, false);
        assert!(!spilled_preview.is_json);
        assert_eq!(spilled_preview.text, r#"{"spilled":true"#);

        // Huge body above PLAIN_TEXT_LIMIT_BYTES skips JSON re-indentation for responsiveness.
        let huge = format!("{{\"k\":\"{}\"}}", "x".repeat(PLAIN_TEXT_LIMIT_BYTES));
        let doc = viewer_document_with_preview(Some(&huge), None, false, false);
        assert!(!doc.is_json);
        assert_eq!(doc.text.len(), huge.len());
    }
}
