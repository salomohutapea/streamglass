//! 1-to-1 port of `backend/custom_fields.py`:
//! request/response/event JSONPath and header extraction, Python-compatible compact display
//! formatting & container summaries, incremental SSE cursoring & body parse caching,
//! bounded 4-entry full-inspector LRU cache, newest-first time-sliced `drain`, and serialized
//! scripted `onCustomField` evaluation via [`CustomFieldScriptRunner`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::lan_guard::fnmatch_case;
use crate::models::{
    CaptureRecord, CoreError, CustomFieldConfig, CustomFieldScriptRequest, CustomFieldScriptRunner,
    ENDED_STATES, FieldLocation, HttpMessage,
};
use crate::productivity::{
    JsonPathToken, MAX_ANALYSIS_BYTES, MAX_JSONPATH_RESULTS, parse_json_path,
};
use crate::security::format_python_float;

pub const MAX_VALUES: usize = 5;
pub const MAX_TEXT: usize = 256;
pub const MAX_FULL_TEXT: usize = 64 * 1024;
pub const FULL_CACHE_CAP: usize = 4;
pub const MAX_EVENTS: usize = 20_000;
pub const EVENT_BUDGET: usize = 32 * 1024 * 1024;
pub const DRAIN_SLICE: Duration = Duration::from_millis(8);

/// Minimal location descriptor exposed on [`CustomFieldResult`] (`custom_fields.py:244`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldLocationSummary {
    pub source: String,
    pub path: String,
}

/// Extracted or script-transformed custom field entry (`custom_fields.py:244-247`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomFieldResult {
    pub id: String,
    pub name: String,
    pub locations: Vec<FieldLocationSummary>,
    pub values: Vec<String>,
    pub summaries: Vec<Option<String>>,
    pub count: usize,
    pub state: String,
    pub limited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Short size label for containers; `None` for scalars (`custom_fields.py:37-43`).
pub fn summarize_value(value: &Value) -> Option<String> {
    match value {
        Value::Array(arr) => Some(format!(
            "[{} item{}]",
            arr.len(),
            if arr.len() == 1 { "" } else { "s" }
        )),
        Value::Object(map) => Some(format!(
            "{{{} key{}}}",
            map.len(),
            if map.len() == 1 { "" } else { "s" }
        )),
        _ => None,
    }
}

/// Format JSON with Python's default `(", ", ": ")` separators and `ensure_ascii=False`,
/// stopping once `limit` characters have been produced.
fn format_python_json_bounded(value: &Value, limit: usize, out: &mut String) {
    if out.chars().count() > limit {
        return;
    }
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                let _ = write!(out, "{i}");
            } else if let Some(u) = n.as_u64() {
                let _ = write!(out, "{u}");
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    out.push_str(&format_python_float(f));
                } else if f.is_sign_positive() {
                    out.push_str("Infinity");
                } else {
                    out.push_str("-Infinity");
                }
            }
        }
        Value::String(s) => {
            if let Ok(quoted) = serde_json::to_string(s) {
                out.push_str(&quoted);
            }
        }
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                format_python_json_bounded(item, limit, out);
                if out.chars().count() > limit {
                    break;
                }
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (idx, (k, v)) in map.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                if let Ok(quoted_k) = serde_json::to_string(k) {
                    out.push_str(&quoted_k);
                }
                out.push_str(": ");
                format_python_json_bounded(v, limit, out);
                if out.chars().count() > limit {
                    break;
                }
            }
            out.push('}');
        }
    }
}

/// Display text and truncation flag (`custom_fields.py:46-60`):
/// strings are raw, everything else uses Python-style JSON (`", "` and `": "`).
pub fn render_value(value: &Value, limit: usize) -> (String, bool) {
    if let Value::String(s) = value {
        let cut = s.chars().count() > limit;
        let shown = if cut {
            s.chars().take(limit).collect()
        } else {
            s.clone()
        };
        return (shown, cut);
    }
    let mut text = String::new();
    format_python_json_bounded(value, limit, &mut text);
    let cut = text.chars().count() > limit;
    if cut {
        text = text.chars().take(limit).collect();
    }
    (text, cut)
}

const MAX_RAW_JSON_DEPTH: usize = 128;

/// JSON AST preserving verbatim arbitrary-precision integer literals like Python `json.loads`.
#[derive(Debug, Clone)]
enum RawJson {
    Null,
    Bool(bool),
    Int(String),
    Float(f64),
    String(String),
    Array(Vec<RawJson>),
    Object(Vec<(String, RawJson)>),
}

struct RawJsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> RawJsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_hex4(&mut self) -> Result<u16, ()> {
        let slice = self.bytes.get(self.pos..self.pos + 4).ok_or(())?;
        let s = std::str::from_utf8(slice).map_err(|_| ())?;
        let val = u16::from_str_radix(s, 16).map_err(|_| ())?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_string(&mut self) -> Result<String, ()> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err(());
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b == b'"' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                return Err(());
            }
            if b == b'\\' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                let esc = *self.bytes.get(self.pos).ok_or(())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let u1 = self.parse_hex4()?;
                        if (0xd800..=0xdbff).contains(&u1) {
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(());
                            }
                            self.pos += 2;
                            let u2 = self.parse_hex4()?;
                            if !(0xdc00..=0xdfff).contains(&u2) {
                                return Err(());
                            }
                            let cp =
                                0x10000 + (((u1 as u32 - 0xd800) << 10) | (u2 as u32 - 0xdc00));
                            out.push(char::from_u32(cp).ok_or(())?);
                        } else if (0xdc00..=0xdfff).contains(&u1) {
                            return Err(());
                        } else {
                            out.push(char::from_u32(u1 as u32).ok_or(())?);
                        }
                    }
                    _ => return Err(()),
                }
                chunk_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err(())
    }

    fn parse_number(&mut self) -> Result<RawJson, ()> {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos) {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    return Err(());
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(()),
        }

        let mut is_float = false;
        if self.bytes.get(self.pos) == Some(&b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return Err(());
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                return Err(());
            }
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }

        let token = &self.src[start..self.pos];
        if is_float {
            let f: f64 = token.parse().map_err(|_| ())?;
            Ok(RawJson::Float(f))
        } else if token == "-0" {
            Ok(RawJson::Int("0".to_string()))
        } else {
            Ok(RawJson::Int(token.to_string()))
        }
    }

    fn parse_array(&mut self) -> Result<RawJson, ()> {
        self.depth += 1;
        if self.depth > MAX_RAW_JSON_DEPTH {
            return Err(());
        }
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(RawJson::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(()),
            }
        }
        self.depth -= 1;
        Ok(RawJson::Array(items))
    }

    fn parse_object(&mut self) -> Result<RawJson, ()> {
        self.depth += 1;
        if self.depth > MAX_RAW_JSON_DEPTH {
            return Err(());
        }
        self.pos += 1; // '{'
        self.skip_ws();
        let mut entries: Vec<(String, RawJson)> = Vec::new();
        let mut index_by_key: HashMap<String, usize> = HashMap::new();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(RawJson::Object(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err(());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            if let Some(&idx) = index_by_key.get(&key) {
                entries[idx].1 = val;
            } else {
                index_by_key.insert(key.clone(), entries.len());
                entries.push((key, val));
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    break;
                }
                _ => return Err(()),
            }
        }
        self.depth -= 1;
        Ok(RawJson::Object(entries))
    }

    fn parse_value(&mut self) -> Result<RawJson, ()> {
        self.skip_ws();
        match self.bytes.get(self.pos) {
            Some(b'n') => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Ok(RawJson::Null)
                } else {
                    Err(())
                }
            }
            Some(b't') => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Ok(RawJson::Bool(true))
                } else {
                    Err(())
                }
            }
            Some(b'f') => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Ok(RawJson::Bool(false))
                } else {
                    Err(())
                }
            }
            Some(b'"') => self.parse_string().map(RawJson::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err(()),
        }
    }
}

fn parse_raw_json(src: &str) -> Result<RawJson, ()> {
    let mut parser = RawJsonParser::new(src);
    let val = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err(());
    }
    Ok(val)
}

fn select_raw_tokens<'a>(
    value: &'a RawJson,
    tokens: &[JsonPathToken],
) -> Result<Vec<&'a RawJson>, CoreError> {
    let mut values = vec![value];
    for token in tokens {
        let mut result = Vec::new();
        for item in values {
            let remaining = (MAX_JSONPATH_RESULTS + 1).saturating_sub(result.len());
            match token {
                JsonPathToken::Wildcard => match item {
                    RawJson::Object(entries) => {
                        result.extend(entries.iter().map(|(_, v)| v).take(remaining));
                    }
                    RawJson::Array(arr) => {
                        result.extend(arr.iter().take(remaining));
                    }
                    _ => {}
                },
                JsonPathToken::Key(key) => {
                    if let RawJson::Object(entries) = item
                        && let Some((_, found)) = entries.iter().find(|(k, _)| k == key)
                    {
                        result.push(found);
                    }
                }
                JsonPathToken::Index(idx) => {
                    if let RawJson::Array(arr) = item
                        && let Some(found) = arr.get(*idx)
                    {
                        result.push(found);
                    }
                }
            }
            if result.len() > MAX_JSONPATH_RESULTS {
                return Err(CoreError::Validation(
                    "JSONPath expands to more than 10,000 values".to_string(),
                ));
            }
        }
        values = result;
    }
    Ok(values)
}

fn summarize_raw(value: &RawJson) -> Option<String> {
    match value {
        RawJson::Array(arr) => Some(format!(
            "[{} item{}]",
            arr.len(),
            if arr.len() == 1 { "" } else { "s" }
        )),
        RawJson::Object(entries) => Some(format!(
            "{{{} key{}}}",
            entries.len(),
            if entries.len() == 1 { "" } else { "s" }
        )),
        _ => None,
    }
}

fn format_raw_json_bounded(value: &RawJson, limit: usize, out: &mut String) {
    if out.chars().count() > limit {
        return;
    }
    match value {
        RawJson::Null => out.push_str("null"),
        RawJson::Bool(true) => out.push_str("true"),
        RawJson::Bool(false) => out.push_str("false"),
        RawJson::Int(s) => out.push_str(s),
        RawJson::Float(f) => {
            if f.is_finite() {
                out.push_str(&format_python_float(*f));
            } else if f.is_sign_positive() {
                out.push_str("Infinity");
            } else {
                out.push_str("-Infinity");
            }
        }
        RawJson::String(s) => {
            if let Ok(quoted) = serde_json::to_string(s) {
                out.push_str(&quoted);
            }
        }
        RawJson::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                format_raw_json_bounded(item, limit, out);
                if out.chars().count() > limit {
                    break;
                }
            }
            out.push(']');
        }
        RawJson::Object(entries) => {
            out.push('{');
            for (idx, (k, v)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                if let Ok(quoted_k) = serde_json::to_string(k) {
                    out.push_str(&quoted_k);
                }
                out.push_str(": ");
                format_raw_json_bounded(v, limit, out);
                if out.chars().count() > limit {
                    break;
                }
            }
            out.push('}');
        }
    }
}

fn render_raw(value: &RawJson, limit: usize) -> (String, bool) {
    if let RawJson::String(s) = value {
        let cut = s.chars().count() > limit;
        let shown = if cut {
            s.chars().take(limit).collect()
        } else {
            s.clone()
        };
        return (shown, cut);
    }
    let mut text = String::new();
    format_raw_json_bounded(value, limit, &mut text);
    let cut = text.chars().count() > limit;
    if cut {
        text = text.chars().take(limit).collect();
    }
    (text, cut)
}

#[derive(Debug, Clone, Default)]
struct FieldAccumulator {
    values: Vec<String>,
    summaries: Vec<Option<String>>,
    seen: HashSet<String>,
    limited: bool,
    note: Option<String>,
}

impl FieldAccumulator {
    fn is_full(&self) -> bool {
        self.seen.len() > MAX_VALUES
    }

    fn push_rendered(&mut self, shown: String, cut: bool, summary: Option<String>) {
        self.limited |= cut;
        if self.seen.contains(&shown) {
            return;
        }
        if self.is_full() {
            self.limited = true;
            return;
        }
        self.seen.insert(shown.clone());
        if self.values.len() < MAX_VALUES {
            self.values.push(shown);
            self.summaries.push(summary);
        } else {
            self.limited = true;
        }
    }

    fn add(&mut self, value: &Value, limit: usize) {
        let (shown, cut) = render_value(value, limit);
        self.push_rendered(shown, cut, summarize_value(value));
    }

    fn add_raw(&mut self, value: &RawJson, limit: usize) {
        let (shown, cut) = render_raw(value, limit);
        self.push_rendered(shown, cut, summarize_raw(value));
    }

    fn collect_raw(&mut self, doc: &RawJson, tokens: &[JsonPathToken], limit: usize) {
        match select_raw_tokens(doc, tokens) {
            Ok(found) => {
                for val in found {
                    self.add_raw(val, limit);
                    if self.is_full() {
                        break;
                    }
                }
            }
            Err(err) => {
                self.limited = true;
                self.note = Some(err.to_string());
            }
        }
    }
}

fn merge_accumulators(accs: &[&FieldAccumulator]) -> FieldAccumulator {
    if accs.len() == 1 {
        return accs[0].clone();
    }
    let mut out = FieldAccumulator::default();
    let mut shown = HashSet::new();
    for acc in accs {
        out.limited |= acc.limited;
        if out.note.is_none() {
            out.note = acc.note.clone();
        }
        for s in &acc.seen {
            out.seen.insert(s.clone());
        }
        for (val, summary) in acc.values.iter().zip(acc.summaries.iter()) {
            if !shown.contains(val) && out.values.len() < MAX_VALUES {
                shown.insert(val.clone());
                out.values.push(val.clone());
                out.summaries.push(summary.clone());
            }
        }
    }
    out.limited |= out.seen.len() > out.values.len();
    out
}

fn read_body_accs(
    side: &str,
    body: &str,
    unavailable: bool,
    tokens_by_loc: &HashMap<(usize, usize), Vec<JsonPathToken>>,
    indexes: &[(usize, usize)],
    limit: usize,
) -> HashMap<(usize, usize), FieldAccumulator> {
    let mut accs: HashMap<(usize, usize), FieldAccumulator> = indexes
        .iter()
        .map(|&idx| (idx, FieldAccumulator::default()))
        .collect();
    let mut note: Option<String> = None;
    let mut document: Option<RawJson> = None;

    if unavailable {
        note = Some("Body was not fully retained".to_string());
    } else if body.is_empty() {
        return accs;
    } else if body.len() > MAX_ANALYSIS_BYTES {
        note = Some("Body exceeds the 4 MiB field budget".to_string());
    } else {
        match parse_raw_json(body) {
            Ok(val) => document = Some(val),
            Err(()) => {
                let cap_side = match side {
                    "request" => "Request",
                    "response" => "Response",
                    other => other,
                };
                note = Some(format!("{cap_side} body is not JSON"));
            }
        }
    }

    for (&idx, acc) in &mut accs {
        if let Some(n) = &note {
            acc.note = Some(n.clone());
        } else if let Some(doc) = &document
            && let Some(tokens) = tokens_by_loc.get(&idx)
        {
            acc.collect_raw(doc, tokens, limit);
        }
    }
    accs
}

fn headers_for(msg: Option<&HttpMessage>, name: &str, limit: usize) -> FieldAccumulator {
    let mut acc = FieldAccumulator::default();
    let Some(msg) = msg else {
        return acc;
    };
    for (k, v) in &msg.headers {
        if k.eq_ignore_ascii_case(name) {
            acc.add(&Value::String(v.clone()), limit);
        }
    }
    acc
}

#[derive(Debug, Clone)]
struct BodyParseCache {
    body: String,
    unavailable: bool,
    accs: HashMap<(usize, usize), FieldAccumulator>,
}

#[derive(Debug, Clone)]
struct EventScanState {
    cursor: usize,
    stopped: bool,
    budget: usize,
    accs: HashMap<(usize, usize), FieldAccumulator>,
}

#[derive(Debug, Clone)]
struct RecordFieldCacheEntry {
    config_rev: u64,
    key: (String, String),
    fields_snapshot: Vec<CustomFieldConfig>,
    rev: u64,
    matched: Vec<(usize, Vec<usize>)>,
    tokens_by_loc: HashMap<(usize, usize), Vec<JsonPathToken>>,
    bodies: HashMap<&'static str, BodyParseCache>,
    events: Option<EventScanState>,
    results: Vec<CustomFieldResult>,
    display: Option<Vec<CustomFieldResult>>,
    script_rev: Option<u64>,
    script_inputs: HashMap<String, (CustomFieldResult, CustomFieldResult)>,
}

/// Stateful incremental custom-field engine managing per-record caches, 4-entry full LRU cache,
/// and newest-first dirty queue (`custom_fields.py`).
#[derive(Debug, Clone, Default)]
pub struct CustomFieldEngine {
    config_rev: u64,
    short_cache: HashMap<String, RecordFieldCacheEntry>,
    full_cache: HashMap<String, RecordFieldCacheEntry>,
    full_lru: VecDeque<String>,
    dirty: HashSet<String>,
}

impl CustomFieldEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn invalidate_all(
        &mut self,
        record_ids: impl IntoIterator<Item = String>,
        has_fields: bool,
    ) {
        self.config_rev = self.config_rev.wrapping_add(1);
        self.short_cache.clear();
        self.full_cache.clear();
        self.full_lru.clear();
        self.dirty.clear();
        if has_fields {
            self.dirty.extend(record_ids);
        }
    }

    pub fn mark_dirty(&mut self, record_id: &str) {
        self.dirty.insert(record_id.to_string());
    }

    pub fn remove_record(&mut self, record_id: &str) {
        self.short_cache.remove(record_id);
        self.full_cache.remove(record_id);
        self.full_lru.retain(|id| id != record_id);
        self.dirty.remove(record_id);
    }

    pub fn clear_captures(&mut self) {
        self.short_cache.clear();
        self.full_cache.clear();
        self.full_lru.clear();
        self.dirty.clear();
    }

    pub fn dirty_ids(&self) -> &HashSet<String> {
        &self.dirty
    }

    /// Extract raw custom-field results for a single record (`custom_fields.py:180-249`).
    pub fn extract(
        &mut self,
        record: &CaptureRecord,
        record_rev: u64,
        fields: &[CustomFieldConfig],
        full: bool,
    ) -> Vec<CustomFieldResult> {
        if fields.is_empty() || record.kind == "tunnel" {
            return Vec::new();
        }
        let limit = if full { MAX_FULL_TEXT } else { MAX_TEXT };
        let config_rev = self.config_rev;
        let key = (record.url.clone(), record.method.to_ascii_uppercase());

        if full {
            if self.full_cache.contains_key(&record.id) {
                self.full_lru.retain(|id| id != &record.id);
                self.full_lru.push_back(record.id.clone());
            }
        }

        let cache = if full {
            &mut self.full_cache
        } else {
            &mut self.short_cache
        };

        if let Some(entry) = cache.get(&record.id)
            && entry.config_rev == config_rev
            && entry.rev == record_rev
            && entry.key == key
            && entry.fields_snapshot == fields
        {
            return entry.results.clone();
        }

        let needs_rebuild = cache.get(&record.id).is_none_or(|e| {
            e.config_rev != config_rev || e.key != key || e.fields_snapshot != fields
        });

        if needs_rebuild {
            let mut matched = Vec::new();
            let mut tokens_by_loc = HashMap::new();
            for (f_idx, field) in fields.iter().enumerate() {
                let mut hits = Vec::new();
                for (l_idx, loc) in field.locations.iter().enumerate() {
                    if (loc.method == "*" || loc.method.eq_ignore_ascii_case(&key.1))
                        && fnmatch_case(&loc.pattern, &key.0)
                    {
                        hits.push(l_idx);
                        if !loc.source.ends_with("Header")
                            && let Ok(toks) = parse_json_path(&loc.path)
                        {
                            tokens_by_loc.insert((f_idx, l_idx), toks);
                        }
                    }
                }
                if !hits.is_empty() {
                    matched.push((f_idx, hits));
                }
            }
            cache.insert(
                record.id.clone(),
                RecordFieldCacheEntry {
                    config_rev,
                    key: key.clone(),
                    fields_snapshot: fields.to_vec(),
                    rev: record_rev,
                    matched,
                    tokens_by_loc,
                    bodies: HashMap::new(),
                    events: None,
                    results: Vec::new(),
                    display: None,
                    script_rev: None,
                    script_inputs: HashMap::new(),
                },
            );
            if full {
                self.full_lru.retain(|id| id != &record.id);
                self.full_lru.push_back(record.id.clone());
                while cache.len() > FULL_CACHE_CAP {
                    if let Some(oldest) = self.full_lru.pop_front() {
                        cache.remove(&oldest);
                    } else {
                        break;
                    }
                }
            }
        }

        let entry = cache.get_mut(&record.id).unwrap();
        entry.rev = record_rev;
        if entry.matched.is_empty() {
            return entry.results.clone();
        }

        let mut all_locs: Vec<(usize, usize, &FieldLocation)> = Vec::new();
        for (f_idx, hits) in &entry.matched {
            for &l_idx in hits {
                all_locs.push((*f_idx, l_idx, &fields[*f_idx].locations[l_idx]));
            }
        }

        let mut accs: HashMap<(usize, usize), FieldAccumulator> = HashMap::new();

        for (side, msg_opt) in [
            ("request", record.request.as_ref()),
            ("response", record.response.as_ref()),
        ] {
            let body_indexes: Vec<(usize, usize)> = all_locs
                .iter()
                .filter(|(_, _, loc)| loc.source == side)
                .map(|&(f, l, _)| (f, l))
                .collect();
            if !body_indexes.is_empty() {
                let body_str = msg_opt.map(|m| m.body.as_str()).unwrap_or("");
                let unavailable = msg_opt.and_then(|m| m.body_unavailable).unwrap_or(false);
                let need_parse = entry.bodies.get(side).is_none_or(|cached| {
                    cached.body != body_str || cached.unavailable != unavailable
                });
                if need_parse {
                    let parsed = read_body_accs(
                        side,
                        body_str,
                        unavailable,
                        &entry.tokens_by_loc,
                        &body_indexes,
                        limit,
                    );
                    entry.bodies.insert(
                        side,
                        BodyParseCache {
                            body: body_str.to_string(),
                            unavailable,
                            accs: parsed,
                        },
                    );
                }
                if let Some(cached) = entry.bodies.get(side) {
                    for (k, v) in &cached.accs {
                        accs.insert(*k, v.clone());
                    }
                }
            }

            let hdr_source = if side == "request" {
                "requestHeader"
            } else {
                "responseHeader"
            };
            for &(f_idx, l_idx, loc) in &all_locs {
                if loc.source == hdr_source {
                    accs.insert((f_idx, l_idx), headers_for(msg_opt, &loc.path, limit));
                }
            }
        }

        let event_indexes: Vec<(usize, usize)> = all_locs
            .iter()
            .filter(|(_, _, loc)| loc.source == "event")
            .map(|&(f, l, _)| (f, l))
            .collect();
        if !event_indexes.is_empty() {
            let needs_reset = entry
                .events
                .as_ref()
                .is_none_or(|st| record.events.len() < st.cursor);
            if needs_reset {
                entry.events = Some(EventScanState {
                    cursor: 0,
                    stopped: false,
                    budget: EVENT_BUDGET,
                    accs: event_indexes
                        .iter()
                        .map(|&idx| (idx, FieldAccumulator::default()))
                        .collect(),
                });
            }
            if let Some(ev_state) = &mut entry.events {
                read_events_incremental(
                    ev_state,
                    &record.events,
                    &entry.tokens_by_loc,
                    &event_indexes,
                    limit,
                );
                for (k, v) in &ev_state.accs {
                    accs.insert(*k, v.clone());
                }
            }
        }

        let finished = ENDED_STATES.contains(&record.state.as_str());
        let gap = record
            .capture_warning
            .as_deref()
            .is_some_and(|w| !w.is_empty())
            || record.events.len() < record.event_count as usize;

        let mut results = Vec::with_capacity(entry.matched.len());
        for (f_idx, hits) in &entry.matched {
            let field = &fields[*f_idx];
            let locations: Vec<&FieldLocation> =
                hits.iter().map(|&l| &field.locations[l]).collect();
            let loc_accs: Vec<&FieldAccumulator> =
                hits.iter().map(|&l| &accs[&(*f_idx, l)]).collect();
            let merged = merge_accumulators(&loc_accs);
            let incomplete = gap
                && hits
                    .iter()
                    .zip(locations.iter())
                    .any(|(&l, loc)| loc.source == "event" && accs[&(*f_idx, l)].values.is_empty());
            let note = merged.note.clone().or_else(|| {
                if incomplete {
                    Some("SSE event history is incomplete".to_string())
                } else {
                    None
                }
            });
            let pending = !finished
                && locations.iter().any(|loc| {
                    matches!(loc.source.as_str(), "response" | "event" | "responseHeader")
                });
            let state_name = if !merged.values.is_empty() {
                "found"
            } else if pending {
                "pending"
            } else if note.is_some() {
                "unknown"
            } else {
                "missing"
            };
            let out_note = if merged.values.is_empty() { note } else { None };
            results.push(CustomFieldResult {
                id: field.id.clone(),
                name: field.name.clone(),
                locations: locations
                    .iter()
                    .map(|l| FieldLocationSummary {
                        source: l.source.clone(),
                        path: l.path.clone(),
                    })
                    .collect(),
                values: merged.values,
                summaries: merged.summaries,
                count: merged.seen.len(),
                state: state_name.to_string(),
                limited: merged.limited,
                note: out_note,
            });
        }
        entry.results = results.clone();
        results
    }

    /// Read display values without exposing untransformed inputs of scripted fields (`custom_fields.py:256-267`).
    pub fn evaluate(
        &mut self,
        record: &CaptureRecord,
        record_rev: u64,
        fields: &[CustomFieldConfig],
        full: bool,
    ) -> Vec<CustomFieldResult> {
        let results = self.extract(record, record_rev, fields, full);
        let scripts: HashSet<&str> = fields
            .iter()
            .filter(|f| f.script.as_deref().is_some_and(|s| !s.trim().is_empty()))
            .map(|f| f.id.as_str())
            .collect();
        if scripts.is_empty() {
            return results;
        }
        let cache = if full {
            &self.full_cache
        } else {
            &self.short_cache
        };
        if let Some(entry) = cache.get(&record.id)
            && entry.script_rev == Some(entry.rev)
            && let Some(display) = &entry.display
        {
            return display.clone();
        }
        results
            .into_iter()
            .map(|r| {
                if scripts.contains(r.id.as_str()) && !r.values.is_empty() {
                    empty_script_result(&r, "pending", "Waiting for the custom field script")
                } else {
                    r
                }
            })
            .collect()
    }

    /// Evaluate full-text custom fields including `onCustomField` scripts (`custom_fields.py:305-340`).
    /// Returns `(full_results, Option<short_display_values_if_changed>)`.
    pub fn evaluate_full(
        &mut self,
        record: &CaptureRecord,
        record_rev: u64,
        fields: &[CustomFieldConfig],
        runner: Option<&dyn CustomFieldScriptRunner>,
    ) -> (Vec<CustomFieldResult>, Option<Vec<Value>>) {
        let has_scripts = fields
            .iter()
            .any(|f| f.script.as_deref().is_some_and(|s| !s.trim().is_empty()));
        if !has_scripts {
            let res = self.evaluate(record, record_rev, fields, true);
            return (res, None);
        }

        let short = self.extract(record, record_rev, fields, false);
        let results = self.extract(record, record_rev, fields, true);
        if results.is_empty() {
            return (results, None);
        }

        if let Some(full_entry) = self.full_cache.get(&record.id)
            && full_entry.script_rev == Some(record_rev)
            && let Some(display) = &full_entry.display
        {
            return (display.clone(), None);
        }

        let scripts: HashMap<&str, &str> = fields
            .iter()
            .filter_map(|f| {
                f.script
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| (f.id.as_str(), s))
            })
            .collect();

        let previous_inputs = self
            .full_cache
            .get(&record.id)
            .map(|e| e.script_inputs.clone())
            .unwrap_or_default();

        let mut transformed: HashMap<String, CustomFieldResult> = HashMap::new();
        let mut next_inputs: HashMap<String, (CustomFieldResult, CustomFieldResult)> =
            HashMap::new();

        for result in &results {
            let Some(&source) = scripts.get(result.id.as_str()) else {
                continue;
            };
            if result.values.is_empty() {
                continue;
            }
            let out = match previous_inputs.get(&result.id) {
                Some((prev_in, prev_out)) if prev_in == result => prev_out.clone(),
                _ => run_field_script(record, source, result, runner),
            };
            transformed.insert(result.id.clone(), out.clone());
            next_inputs.insert(result.id.clone(), (result.clone(), out));
        }

        let full_display: Vec<CustomFieldResult> = results
            .iter()
            .map(|r| transformed.get(&r.id).cloned().unwrap_or_else(|| r.clone()))
            .collect();
        let short_display: Vec<CustomFieldResult> = short
            .iter()
            .map(|r| {
                transformed
                    .get(&r.id)
                    .map(compact_result)
                    .unwrap_or_else(|| r.clone())
            })
            .collect();

        let prev_short_display = self
            .short_cache
            .get(&record.id)
            .and_then(|e| e.display.as_ref());
        let changed = prev_short_display != Some(&short_display);

        if let Some(fe) = self.full_cache.get_mut(&record.id) {
            fe.display = Some(full_display.clone());
            fe.script_rev = Some(record_rev);
            fe.script_inputs = next_inputs;
        }
        if let Some(se) = self.short_cache.get_mut(&record.id) {
            se.display = Some(short_display.clone());
            se.script_rev = Some(record_rev);
        }

        let row_values = if changed {
            Some(
                short_display
                    .into_iter()
                    .filter_map(|r| serde_json::to_value(r).ok())
                    .collect(),
            )
        } else {
            None
        };

        (full_display, row_values)
    }

    /// Evaluate queued dirty records, newest first (`started_at` descending), up to `budget`
    /// (at least one is always evaluated). Updates `field_row_cache` and returns `true` if any
    /// row's field results changed (`custom_fields.py:347-360`).
    pub fn drain(
        &mut self,
        records: &HashMap<String, CaptureRecord>,
        record_revs: &HashMap<String, u64>,
        fields: &[CustomFieldConfig],
        field_row_cache: &mut HashMap<String, Vec<Value>>,
        budget: Duration,
    ) -> bool {
        self.dirty.retain(|id| records.contains_key(id));
        if self.dirty.is_empty() {
            return false;
        }
        let mut queue: Vec<String> = self.dirty.iter().cloned().collect();
        queue.sort_by(|a, b| {
            let sa = records.get(a).map(|r| r.started_at).unwrap_or(0.0);
            let sb = records.get(b).map(|r| r.started_at).unwrap_or(0.0);
            sb.total_cmp(&sa).then_with(|| b.cmp(a))
        });

        let start = Instant::now();
        let mut any_changed = false;
        for id in queue {
            self.dirty.remove(&id);
            let Some(record) = records.get(&id) else {
                continue;
            };
            let rev = record_revs.get(&id).copied().unwrap_or(0);
            let before = self
                .short_cache
                .get(&id)
                .map(|e| e.results.clone())
                .unwrap_or_default();
            let after = self.evaluate(record, rev, fields, false);
            if after != before {
                any_changed = true;
            }
            if after.is_empty() {
                field_row_cache.remove(&id);
            } else {
                let row_vals: Vec<Value> = after
                    .iter()
                    .filter_map(|r| serde_json::to_value(r).ok())
                    .collect();
                if field_row_cache.get(&id) != Some(&row_vals) {
                    field_row_cache.insert(id, row_vals);
                    any_changed = true;
                }
            }
            if start.elapsed() >= budget {
                break;
            }
        }
        any_changed
    }

    /// Evaluate the single newest dirty record with `evaluate_full` (for scripted fields worker).
    pub fn drain_one_scripted(
        &mut self,
        records: &HashMap<String, CaptureRecord>,
        record_revs: &HashMap<String, u64>,
        fields: &[CustomFieldConfig],
        field_row_cache: &mut HashMap<String, Vec<Value>>,
        runner: Option<&dyn CustomFieldScriptRunner>,
    ) -> bool {
        self.dirty.retain(|id| records.contains_key(id));
        let newest = self
            .dirty
            .iter()
            .max_by(|a, b| {
                let sa = records.get(*a).map(|r| r.started_at).unwrap_or(0.0);
                let sb = records.get(*b).map(|r| r.started_at).unwrap_or(0.0);
                sa.total_cmp(&sb).then_with(|| a.cmp(b))
            })
            .cloned();
        let Some(id) = newest else {
            return false;
        };
        self.dirty.remove(&id);
        let Some(record) = records.get(&id) else {
            return false;
        };
        let rev = record_revs.get(&id).copied().unwrap_or(0);
        let (_, row_update) = self.evaluate_full(record, rev, fields, runner);
        if let Some(vals) = row_update {
            field_row_cache.insert(id, vals);
            return true;
        }
        false
    }
}

fn read_events_incremental(
    state: &mut EventScanState,
    events: &[crate::models::SseEvent],
    tokens_by_loc: &HashMap<(usize, usize), Vec<JsonPathToken>>,
    indexes: &[(usize, usize)],
    limit: usize,
) {
    let mut live: Vec<(usize, usize)> = indexes
        .iter()
        .copied()
        .filter(|idx| !state.accs[idx].is_full())
        .collect();
    let mut position = state.cursor;

    while position < events.len() && !live.is_empty() && !state.stopped {
        if position >= MAX_EVENTS || state.budget == 0 {
            state.stopped = true;
            for idx in &live {
                if let Some(acc) = state.accs.get_mut(idx) {
                    acc.limited = true;
                    acc.note = Some("SSE event scan limit reached".to_string());
                }
            }
            break;
        }
        let data = events[position].data.as_deref();
        position += 1;
        let Some(data) = data else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        state.budget = state.budget.saturating_sub(data.len());
        if data.len() > MAX_ANALYSIS_BYTES {
            for idx in &live {
                if let Some(acc) = state.accs.get_mut(idx) {
                    acc.limited = true;
                    acc.note = Some("Body exceeds the 4 MiB field budget".to_string());
                }
            }
            continue;
        }
        let Ok(document) = parse_raw_json(data) else {
            continue;
        };
        for idx in &live {
            if let (Some(acc), Some(tokens)) = (state.accs.get_mut(idx), tokens_by_loc.get(idx)) {
                acc.collect_raw(&document, tokens, limit);
            }
        }
        live.retain(|idx| !state.accs[idx].is_full());
    }

    state.cursor = if live.is_empty() || state.stopped {
        events.len()
    } else {
        position
    };
}

fn empty_script_result(result: &CustomFieldResult, state: &str, note: &str) -> CustomFieldResult {
    CustomFieldResult {
        id: result.id.clone(),
        name: result.name.clone(),
        locations: result.locations.clone(),
        values: Vec::new(),
        summaries: Vec::new(),
        count: 0,
        state: state.to_string(),
        limited: result.limited,
        note: Some(note.to_string()),
    }
}

fn compact_result(result: &CustomFieldResult) -> CustomFieldResult {
    let mut limited = result.limited;
    let values = result
        .values
        .iter()
        .map(|v| {
            if v.chars().count() > MAX_TEXT {
                limited = true;
                v.chars().take(MAX_TEXT).collect()
            } else {
                v.clone()
            }
        })
        .collect();
    CustomFieldResult {
        id: result.id.clone(),
        name: result.name.clone(),
        locations: result.locations.clone(),
        values,
        summaries: result.summaries.clone(),
        count: result.count,
        state: result.state.clone(),
        limited,
        note: result.note.clone(),
    }
}

fn run_field_script(
    record: &CaptureRecord,
    source: &str,
    result: &CustomFieldResult,
    runner: Option<&dyn CustomFieldScriptRunner>,
) -> CustomFieldResult {
    let Some(runner) = runner else {
        return empty_script_result(
            result,
            "unknown",
            "Custom field script worker is unavailable",
        );
    };
    let req = CustomFieldScriptRequest {
        source: source.to_string(),
        values: result.values.clone(),
        name: result.name.clone(),
        url: record.url.clone(),
        method: record.method.clone(),
    };
    let values = match runner.evaluate_custom_field(req) {
        Ok(vals) => vals,
        Err(_) => {
            return empty_script_result(
                result,
                "unknown",
                "Custom field script failed. Check the script in Custom Fields.",
            );
        }
    };
    let mut acc = FieldAccumulator::default();
    for val in &values {
        acc.add(val, MAX_FULL_TEXT);
        if acc.is_full() {
            break;
        }
    }
    if let Some(note) = &acc.note {
        return empty_script_result(result, "unknown", note);
    }
    CustomFieldResult {
        id: result.id.clone(),
        name: result.name.clone(),
        locations: result.locations.clone(),
        values: acc.values.clone(),
        summaries: acc.summaries,
        count: acc.seen.len(),
        state: if acc.values.is_empty() {
            "missing".to_string()
        } else {
            "found".to_string()
        },
        limited: result.limited || acc.limited,
        note: None,
    }
}

// Keep unused-import-free helper for converting `Map<String, Value>` if needed by callers
#[allow(dead_code)]
fn _ensure_map_ref(_: &Map<String, Value>) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{CoreError, SseEvent};

    fn field(id: &str, source: &str, path: &str) -> CustomFieldConfig {
        CustomFieldConfig {
            id: id.to_string(),
            name: id.to_string(),
            locations: vec![FieldLocation {
                pattern: "*".to_string(),
                method: "*".to_string(),
                source: source.to_string(),
                path: path.to_string(),
            }],
            script: None,
        }
    }

    fn sample_record(id: &str, started_at: f64) -> CaptureRecord {
        CaptureRecord {
            id: id.to_string(),
            kind: "request".to_string(),
            url: "https://api.example.test/search?q=1".to_string(),
            method: "POST".to_string(),
            started_at,
            state: "complete".to_string(),
            request: Some(HttpMessage {
                headers: vec![("X-Trace".to_string(), "t-1".to_string())],
                body: r#"{"searchId":"s-1"}"#.to_string(),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![
                    ("Content-Type".to_string(), "application/json".to_string()),
                    ("x-trace".to_string(), "r-1".to_string()),
                    ("X-TRACE".to_string(), "r-2".to_string()),
                ],
                body: r#"{"id":7,"name":"Ann","arr":[1,2,3],"obj":{"a":1,"b":2},"nothing":null,"tags":["a","b","a"]}"#.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn extraction_python_json_formatting_summaries_and_headers() {
        let mut engine = CustomFieldEngine::new();
        let rec = sample_record("c1", 10.0);
        let fields = vec![
            field("arr", "response", "$.arr"),
            field("obj", "response", "$.obj"),
            field("nil", "response", "$.nothing"),
            field("tags", "response", "$.tags[*]"),
            field("hdr", "responseHeader", "X-TRACE"),
            field("req", "request", "$.searchId"),
        ];
        let res = engine.extract(&rec, 1, &fields, false);
        assert_eq!(res[0].values, vec!["[1, 2, 3]"]);
        assert_eq!(res[0].summaries, vec![Some("[3 items]".to_string())]);
        assert_eq!(res[1].values, vec![r#"{"a": 1, "b": 2}"#]);
        assert_eq!(res[1].summaries, vec![Some("{2 keys}".to_string())]);
        assert_eq!(res[2].values, vec!["null"]);
        assert_eq!(res[2].summaries, vec![None]);
        assert_eq!(res[3].values, vec!["a", "b"]);
        assert_eq!(res[3].count, 2);
        assert!(!res[3].limited);
        assert_eq!(res[4].values, vec!["r-1", "r-2"]);
        assert_eq!(res[5].values, vec!["s-1"]);
    }

    #[test]
    fn incremental_events_newest_first_drain_and_scripted_hides_raw_inputs() {
        let mut engine = CustomFieldEngine::new();
        let mut records = HashMap::new();
        let mut revs = HashMap::new();
        for (idx, t) in [(0, 100.0), (1, 101.0), (2, 102.0)] {
            let mut r = sample_record(&format!("r{idx}"), t);
            r.events = (0..3)
                .map(|n| SseEvent {
                    sequence: n + 1,
                    data: Some(format!(r#"{{"n":{n}}}"#)),
                    event: Some("message".to_string()),
                    id: None,
                    retry: None,
                    raw: None,
                    raw_base64: None,
                    dispatch: None,
                    received_at: None,
                    gap_ms: None,
                    forwarded: None,
                    forwarded_at: None,
                    processed_at: None,
                    timing_deferred: None,
                    extra: Default::default(),
                })
                .collect();
            r.event_count = 3;
            engine.mark_dirty(&r.id);
            revs.insert(r.id.clone(), 1);
            records.insert(r.id.clone(), r);
        }

        let mut row_cache = HashMap::new();
        let fields = vec![field("ev", "event", "$.n")];
        // budget = 0 evaluates exactly 1 record: the newest (`r2`)
        assert!(engine.drain(&records, &revs, &fields, &mut row_cache, Duration::ZERO));
        assert!(row_cache.contains_key("r2"));
        assert!(!row_cache.contains_key("r1"));
        assert!(!row_cache.contains_key("r0"));

        // Drain rest
        assert!(engine.drain(
            &records,
            &revs,
            &fields,
            &mut row_cache,
            Duration::from_secs(5)
        ));
        assert!(engine.dirty_ids().is_empty());
        assert_eq!(row_cache.len(), 3);

        // Scripted field hides untransformed inputs until `evaluate_full` runs
        let mut scripted = field("name", "response", "$.name");
        scripted.script =
            Some("function onCustomField(v){return v.map(x=>x.toUpperCase())}".to_string());
        engine.invalidate_all(records.keys().cloned(), true);
        let pending = engine.evaluate(&records["r2"], 1, &[scripted.clone()], false);
        assert_eq!(pending[0].state, "pending");
        assert!(pending[0].values.is_empty());

        struct UpperRunner;
        impl CustomFieldScriptRunner for UpperRunner {
            fn evaluate_custom_field(
                &self,
                req: CustomFieldScriptRequest,
            ) -> Result<Vec<Value>, CoreError> {
                Ok(req
                    .values
                    .into_iter()
                    .map(|s| Value::String(s.to_uppercase()))
                    .collect())
            }
        }

        let (full_res, row_update) =
            engine.evaluate_full(&records["r2"], 1, &[scripted.clone()], Some(&UpperRunner));
        assert_eq!(full_res[0].values, vec!["ANN"]);
        assert_eq!(full_res[0].state, "found");
        assert!(row_update.is_some());

        // Subsequent `evaluate` returns cached display value
        let cached = engine.evaluate(&records["r2"], 1, &[scripted], false);
        assert_eq!(cached[0].values, vec!["ANN"]);
    }

    #[test]
    fn field_list_change_without_invalidate_rebuilds_cleanly() {
        let mut engine = CustomFieldEngine::new();
        let rec = sample_record("c-rebuild", 10.0);
        let initial = vec![
            field("id", "response", "$.id"),
            field("name", "response", "$.name"),
        ];
        let first = engine.extract(&rec, 1, &initial, false);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].values, vec!["7"]);
        assert_eq!(first[1].values, vec!["Ann"]);

        // Shrink the field list and change the remaining location without calling `invalidate_all()`.
        let shrunk = vec![field("req", "request", "$.searchId")];
        let second = engine.extract(&rec, 1, &shrunk, false);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, "req");
        assert_eq!(second[0].values, vec!["s-1"]);
    }
}
