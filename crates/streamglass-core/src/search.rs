//! 1-to-1 port of `backend/search.py` and `frontend/src/filter-conditions.mjs`:
//! scoped text search (`url`, `request`, `response`, `event`, plus granular header/body/all
//! scopes), all 6 modes (`contains`, `not_contains`, `equals`, `starts_with`, `ends_with`,
//! `wildcard`), Python `casefold()` parity, AND/OR compound conditions (AND binds tighter than OR),
//! `not_contains` quirk (skips records with no texts and rejects partial content), and a bounded
//! multi-entry LRU cache keyed by `(query_key, content_revision)` with per-record signature checks.

use std::collections::{HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::lan_guard::fnmatch_case;
use crate::models::{CaptureRecord, CoreError, HttpMessage, SearchCondition};
use crate::record_order::RecordIds;

pub const MAX_QUERY_CHARS: usize = 1024;
pub const SEARCH_WARNING: &str =
    "Search covers retained text only; some contents were not captured.";
pub const DEFAULT_SEARCH_CACHE_CAPACITY: usize = 32;

/// Search scope. API `/api/search` validates strictly against `Url | Request | Response | Event`;
/// granular scopes (`RequestHeaders`, `RequestBody`, `ResponseHeaders`, `ResponseBody`, `SseEvents`,
/// `All`) are also supported for internal and UI callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    Url,
    Request,
    Response,
    Event,
    RequestHeaders,
    RequestBody,
    ResponseHeaders,
    ResponseBody,
    SseEvents,
    All,
}

impl SearchScope {
    /// Strict parser matching Python `GET /api/search` (`url | request | response | event`).
    pub fn from_api_str(s: &str) -> Result<Self, CoreError> {
        match s {
            "url" => Ok(Self::Url),
            "request" => Ok(Self::Request),
            "response" => Ok(Self::Response),
            "event" => Ok(Self::Event),
            _ => Err(CoreError::Validation(
                "scope must be url, request, response, or event".to_string(),
            )),
        }
    }

    /// Full scope parser including granular scopes and `all`.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        match s {
            "url" => Ok(Self::Url),
            "request" => Ok(Self::Request),
            "response" => Ok(Self::Response),
            "event" => Ok(Self::Event),
            "sse_events" => Ok(Self::SseEvents),
            "request_headers" => Ok(Self::RequestHeaders),
            "request_body" => Ok(Self::RequestBody),
            "response_headers" => Ok(Self::ResponseHeaders),
            "response_body" => Ok(Self::ResponseBody),
            "all" => Ok(Self::All),
            _ => Err(CoreError::Validation("Invalid search scope".to_string())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Url => "url",
            Self::Request => "request",
            Self::Response => "response",
            Self::Event => "event",
            Self::RequestHeaders => "request_headers",
            Self::RequestBody => "request_body",
            Self::ResponseHeaders => "response_headers",
            Self::ResponseBody => "response_body",
            Self::SseEvents => "sse_events",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    Contains,
    NotContains,
    Equals,
    StartsWith,
    EndsWith,
    Wildcard,
}

impl SearchMode {
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        match s {
            "contains" => Ok(Self::Contains),
            "not_contains" => Ok(Self::NotContains),
            "equals" => Ok(Self::Equals),
            "starts_with" => Ok(Self::StartsWith),
            "ends_with" => Ok(Self::EndsWith),
            "wildcard" => Ok(Self::Wildcard),
            _ => Err(CoreError::Validation("Invalid search mode".to_string())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::NotContains => "not_contains",
            Self::Equals => "equals",
            Self::StartsWith => "starts_with",
            Self::EndsWith => "ends_with",
            Self::Wildcard => "wildcard",
        }
    }
}

/// Output shape matching `GET /api/search` (`search.py:56-59`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchResult {
    pub ids: Vec<String>,
    pub incomplete: bool,
    pub warning: Option<String>,
}

/// Python-compatible Unicode `str.casefold()` (handles ASCII fast path, `ß`/`ẞ` -> `ss`,
/// ligatures, Greek final sigma, etc.).
pub fn unicode_casefold(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            'ß' | 'ẞ' => out.push_str("ss"),
            'İ' => out.push_str("i\u{0307}"),
            'ŉ' => out.push_str("\u{02bc}n"),
            'ǰ' => out.push_str("j\u{030c}"),
            'ΐ' => out.push_str("ι\u{0308}\u{0301}"),
            'ΰ' => out.push_str("υ\u{0308}\u{0301}"),
            'ς' => out.push('σ'),
            'µ' => out.push('μ'),
            'ſ' => out.push('s'),
            'ﬀ' => out.push_str("ff"),
            'ﬁ' => out.push_str("fi"),
            'ﬂ' => out.push_str("fl"),
            'ﬃ' => out.push_str("ffi"),
            'ﬄ' => out.push_str("ffl"),
            'ﬅ' | 'ﬆ' => out.push_str("st"),
            'ẛ' => out.push_str("ṡ"),
            _ => {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn push_message_headers(msg: &HttpMessage, texts: &mut Vec<String>) {
    for (name, value) in &msg.headers {
        if !name.is_empty() {
            texts.push(name.clone());
        }
        if !value.is_empty() {
            texts.push(value.clone());
        }
    }
}

fn push_message_bodies(msg: &HttpMessage, texts: &mut Vec<String>) {
    if !msg.body.is_empty() {
        texts.push(msg.body.clone());
    }
    if let Some(preview) = &msg.body_preview
        && !preview.is_empty()
    {
        texts.push(preview.clone());
    }
}

/// Extract searchable texts and `partial` flag for a single capture record (`search.py:6-29`).
pub fn record_snapshot(record: &CaptureRecord, scope: SearchScope) -> (Vec<String>, bool) {
    let mut texts = Vec::new();
    let mut partial = false;

    match scope {
        SearchScope::Url => {
            if !record.url.is_empty() {
                texts.push(record.url.clone());
            }
        }
        SearchScope::Event | SearchScope::SseEvents => {
            for ev in &record.events {
                if let Some(v) = &ev.event
                    && !v.is_empty()
                {
                    texts.push(v.clone());
                }
                if let Some(v) = &ev.data
                    && !v.is_empty()
                {
                    texts.push(v.clone());
                }
                if let Some(v) = &ev.id
                    && !v.is_empty()
                {
                    texts.push(v.clone());
                }
                if let Some(r) = ev.retry {
                    texts.push(r.to_string());
                }
            }
            partial = record
                .capture_warning
                .as_ref()
                .is_some_and(|w| !w.is_empty())
                || record.event_count > record.events.len() as u64
                || record.events_file.as_deref().is_some_and(|s| !s.is_empty());
        }
        SearchScope::Request => {
            if let Some(msg) = &record.request {
                push_message_headers(msg, &mut texts);
                push_message_bodies(msg, &mut texts);
                if !record.url.is_empty() {
                    texts.push(record.url.clone());
                }
                if !record.method.is_empty() {
                    texts.push(record.method.clone());
                }
                partial = msg.body_unavailable.unwrap_or(false) || msg.has_stored_body();
            }
        }
        SearchScope::Response => {
            if let Some(msg) = &record.response {
                push_message_headers(msg, &mut texts);
                push_message_bodies(msg, &mut texts);
                if let Some(code) = record.status_code.or(msg.status_code) {
                    texts.push(code.to_string());
                }
                partial = msg.body_unavailable.unwrap_or(false) || msg.has_stored_body();
            }
        }
        SearchScope::RequestHeaders => {
            if let Some(msg) = &record.request {
                push_message_headers(msg, &mut texts);
                if !record.url.is_empty() {
                    texts.push(record.url.clone());
                }
                if !record.method.is_empty() {
                    texts.push(record.method.clone());
                }
            }
        }
        SearchScope::RequestBody => {
            if let Some(msg) = &record.request {
                push_message_bodies(msg, &mut texts);
                partial = msg.body_unavailable.unwrap_or(false) || msg.has_stored_body();
            }
        }
        SearchScope::ResponseHeaders => {
            if let Some(msg) = &record.response {
                push_message_headers(msg, &mut texts);
                if let Some(code) = record.status_code.or(msg.status_code) {
                    texts.push(code.to_string());
                }
            }
        }
        SearchScope::ResponseBody => {
            if let Some(msg) = &record.response {
                push_message_bodies(msg, &mut texts);
                partial = msg.body_unavailable.unwrap_or(false) || msg.has_stored_body();
            }
        }
        SearchScope::All => {
            let (t_url, p_url) = record_snapshot(record, SearchScope::Url);
            let (t_req, p_req) = record_snapshot(record, SearchScope::Request);
            let (t_res, p_res) = record_snapshot(record, SearchScope::Response);
            let (t_ev, p_ev) = record_snapshot(record, SearchScope::Event);
            texts.extend(t_url);
            texts.extend(t_req);
            texts.extend(t_res);
            texts.extend(t_ev);
            partial = p_url || p_req || p_res || p_ev;
        }
    }

    (texts, partial)
}

fn match_folded(folded_text: &str, folded_query: &str, mode: SearchMode) -> bool {
    match mode {
        SearchMode::Contains | SearchMode::NotContains => folded_text.contains(folded_query),
        SearchMode::Equals => folded_text == folded_query,
        SearchMode::StartsWith => folded_text.starts_with(folded_query),
        SearchMode::EndsWith => folded_text.ends_with(folded_query),
        SearchMode::Wildcard => fnmatch_case(folded_query, folded_text),
    }
}

/// Evaluate a single record for `(folded_query, mode)`.
/// Preserves the 1-to-1 Python quirk: an empty query matches everything, while a non-empty
/// query skips records with no texts even for `not_contains` (`search.py:45-52`).
pub fn evaluate_record(
    record: &CaptureRecord,
    scope: SearchScope,
    folded_query: &str,
    mode: SearchMode,
) -> (bool, bool) {
    let (texts, partial) = record_snapshot(record, scope);
    if folded_query.is_empty() {
        return (true, partial);
    }
    if texts.is_empty() {
        return (false, partial);
    }
    let found = texts
        .iter()
        .any(|text| match_folded(&unicode_casefold(text), folded_query, mode));
    let accepted = if mode == SearchMode::NotContains {
        !found && !partial
    } else {
        found
    };
    (accepted, partial)
}

/// Stateless evaluation over a slice of records (`search.py:56-59`).
pub fn evaluate_records(
    records: &[&CaptureRecord],
    scope: SearchScope,
    query: &str,
    mode: SearchMode,
) -> Result<SearchResult, CoreError> {
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(CoreError::Validation(
            "Search query exceeds 1024 characters".to_string(),
        ));
    }
    let folded_query = unicode_casefold(query);
    let mut ids = Vec::new();
    let mut incomplete = false;
    for record in records {
        let (matched, partial) = evaluate_record(record, scope, &folded_query, mode);
        incomplete |= partial;
        if matched {
            ids.push(record.id.clone());
        }
    }
    Ok(SearchResult {
        ids,
        incomplete,
        warning: if incomplete {
            Some(SEARCH_WARNING.to_string())
        } else {
            None
        },
    })
}

/// Combine per-condition ID sets with AND/OR where AND binds tighter than OR (`filter-conditions.mjs:26-42`).
/// Conditions with empty query text are ignored; when no condition is active, all `ordered_ids` are returned.
pub fn combine_condition_matches(
    ordered_ids: &[String],
    conditions: &[(&str, &HashSet<String>, &str)], // (joiner, matched_ids, query)
) -> Vec<String> {
    let mut groups: Vec<Vec<&HashSet<String>>> = Vec::new();
    for &(joiner, ids, query) in conditions {
        if query.is_empty() {
            continue;
        }
        if groups.is_empty() || joiner == "or" {
            groups.push(vec![ids]);
        } else {
            groups.last_mut().unwrap().push(ids);
        }
    }
    if groups.is_empty() {
        return ordered_ids.to_vec();
    }
    let mut accepted = HashSet::new();
    for group in &groups {
        let (&first, rest) = group.split_first().expect("non-empty group");
        for id in first {
            if rest.iter().all(|set| set.contains(id)) {
                accepted.insert(id.as_str());
            }
        }
    }
    ordered_ids
        .iter()
        .filter(|id| accepted.contains(id.as_str()))
        .cloned()
        .collect()
}

/// Evaluate base condition + extra `SearchCondition`s (`AND`/`OR`, AND tighter than OR).
pub fn evaluate_compound(
    records: &[&CaptureRecord],
    base_scope: SearchScope,
    base_query: &str,
    base_mode: SearchMode,
    extra_conditions: &[SearchCondition],
) -> Result<SearchResult, CoreError> {
    let mut parsed_conds = Vec::with_capacity(extra_conditions.len());
    for cond in extra_conditions {
        if cond.filter.chars().count() > MAX_QUERY_CHARS {
            return Err(CoreError::Validation(
                "Search query exceeds 1024 characters".to_string(),
            ));
        }
        if !matches!(cond.joiner.as_str(), "and" | "or") {
            return Err(CoreError::Validation(
                "Invalid search condition joiner".to_string(),
            ));
        }
        let s = SearchScope::parse(&cond.scope)?;
        let m = SearchMode::parse(&cond.mode)?;
        parsed_conds.push((cond.joiner.as_str(), s, m, cond.filter.as_str()));
    }

    let base_res = evaluate_records(records, base_scope, base_query, base_mode)?;
    let ordered_ids: Vec<String> = records.iter().map(|r| r.id.clone()).collect();
    if parsed_conds.is_empty() {
        return Ok(base_res);
    }

    let base_set: HashSet<String> = base_res.ids.into_iter().collect();
    let mut extra_sets = Vec::with_capacity(parsed_conds.len());
    let mut any_incomplete = base_res.incomplete;

    for &(_, scope, mode, query) in &parsed_conds {
        if query.is_empty() {
            extra_sets.push(HashSet::new());
            continue;
        }
        let res = evaluate_records(records, scope, query, mode)?;
        any_incomplete |= res.incomplete;
        extra_sets.push(res.ids.into_iter().collect());
    }

    let mut combined_inputs: Vec<(&str, &HashSet<String>, &str)> =
        Vec::with_capacity(1 + parsed_conds.len());
    combined_inputs.push(("and", &base_set, base_query));
    for (idx, &(joiner, _, _, query)) in parsed_conds.iter().enumerate() {
        combined_inputs.push((joiner, &extra_sets[idx], query));
    }

    let ids = combine_condition_matches(&ordered_ids, &combined_inputs);
    Ok(SearchResult {
        ids,
        incomplete: any_incomplete,
        warning: if any_incomplete {
            Some(SEARCH_WARNING.to_string())
        } else {
            None
        },
    })
}

/// Key for a single-scope search cache entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SearchCacheKey {
    pub scope: SearchScope,
    pub folded_query: String,
    pub mode: SearchMode,
}

/// Per-record signature (`search.py:69-72`) to avoid re-scanning unchanged records on poll/save.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordSignature {
    rev: u64,
    url: String,
    method: String,
    status_code: Option<u16>,
    has_request: bool,
    request_unavailable: Option<bool>,
    request_stored: Option<bool>,
    request_body_len: usize,
    request_headers_len: usize,
    has_response: bool,
    response_unavailable: Option<bool>,
    response_stored: Option<bool>,
    response_body_len: usize,
    response_headers_len: usize,
    events_len: usize,
    event_count: u64,
    events_file: Option<String>,
    capture_warning: Option<String>,
}

impl RecordSignature {
    fn from_record(record: &CaptureRecord, rev: u64) -> Self {
        Self {
            rev,
            url: record.url.clone(),
            method: record.method.clone(),
            status_code: record.status_code,
            has_request: record.request.is_some(),
            request_unavailable: record.request.as_ref().and_then(|r| r.body_unavailable),
            request_stored: record.request.as_ref().and_then(|r| r.body_stored),
            request_body_len: record.request.as_ref().map_or(0, |r| r.body.len()),
            request_headers_len: record.request.as_ref().map_or(0, |r| r.headers.len()),
            has_response: record.response.is_some(),
            response_unavailable: record.response.as_ref().and_then(|r| r.body_unavailable),
            response_stored: record.response.as_ref().and_then(|r| r.body_stored),
            response_body_len: record.response.as_ref().map_or(0, |r| r.body.len()),
            response_headers_len: record.response.as_ref().map_or(0, |r| r.headers.len()),
            events_len: record.events.len(),
            event_count: record.event_count,
            events_file: record.events_file.clone(),
            capture_warning: record.capture_warning.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct CachedQueryEntry {
    content_revision: u64,
    per_record: HashMap<String, (RecordSignature, bool, bool)>,
    result: SearchResult,
}

/// Bounded multi-entry LRU search cache keyed by `(SearchCacheKey, content_revision)`.
/// Eliminates the 1-entry cache churn bug while keeping exact Python result semantics and
/// incremental per-record re-checking on capture updates.
#[derive(Debug, Clone)]
pub struct SearchCache {
    capacity: usize,
    entries: HashMap<SearchCacheKey, CachedQueryEntry>,
    lru_order: VecDeque<SearchCacheKey>,
    #[cfg(test)]
    pub(crate) evaluations: usize,
}

impl Default for SearchCache {
    fn default() -> Self {
        Self::new(DEFAULT_SEARCH_CACHE_CAPACITY)
    }
}

impl SearchCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            lru_order: VecDeque::new(),
            #[cfg(test)]
            evaluations: 0,
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.lru_order.clear();
    }

    fn touch(&mut self, key: &SearchCacheKey) {
        self.lru_order.retain(|k| k != key);
        self.lru_order.push_back(key.clone());
    }

    fn insert_entry(&mut self, key: SearchCacheKey, entry: CachedQueryEntry) {
        if !self.entries.contains_key(&key) && self.entries.len() >= self.capacity {
            while let Some(oldest) = self.lru_order.pop_front() {
                if self.entries.remove(&oldest).is_some() {
                    break;
                }
            }
        }
        self.entries.insert(key.clone(), entry);
        self.touch(&key);
    }

    /// Execute a single-scope search against `records` (in insertion order `record_order`)
    /// using the multi-entry LRU cache and per-record signature incremental updates.
    pub fn search(
        &mut self,
        record_order: &(impl RecordIds + ?Sized),
        records: &HashMap<String, CaptureRecord>,
        record_revs: &HashMap<String, u64>,
        content_revision: u64,
        scope: SearchScope,
        query: &str,
        mode: SearchMode,
    ) -> Result<SearchResult, CoreError> {
        if query.chars().count() > MAX_QUERY_CHARS {
            return Err(CoreError::Validation(
                "Search query exceeds 1024 characters".to_string(),
            ));
        }

        let key = SearchCacheKey {
            scope,
            folded_query: unicode_casefold(query),
            mode,
        };

        if let Some(entry) = self.entries.get(&key)
            && entry.content_revision == content_revision
            && entry.per_record.len() == record_order.id_count()
        {
            let cloned = entry.result.clone();
            self.touch(&key);
            return Ok(cloned);
        }

        let prev_per_record = self.entries.get(&key).map(|e| &e.per_record);

        let mut next_per_record = HashMap::with_capacity(record_order.id_count());
        let mut ids = Vec::new();
        let mut incomplete = false;

        for id in record_order.each_id() {
            let Some(record) = records.get(id) else {
                continue;
            };
            let rev = record_revs.get(id).copied().unwrap_or(0);
            let sig = RecordSignature::from_record(record, rev);
            let (matched, partial) = match prev_per_record.and_then(|m| m.get(id)) {
                Some((prev_sig, m, p)) if prev_sig == &sig => (*m, *p),
                _ => {
                    #[cfg(test)]
                    {
                        self.evaluations += 1;
                    }
                    evaluate_record(record, scope, &key.folded_query, mode)
                }
            };
            incomplete |= partial;
            if matched {
                ids.push(id.clone());
            }
            next_per_record.insert(id.clone(), (sig, matched, partial));
        }

        let result = SearchResult {
            ids,
            incomplete,
            warning: if incomplete {
                Some(SEARCH_WARNING.to_string())
            } else {
                None
            },
        };

        self.insert_entry(
            key,
            CachedQueryEntry {
                content_revision,
                per_record: next_per_record,
                result: result.clone(),
            },
        );
        Ok(result)
    }

    /// Execute a compound search (base condition + extra AND/OR conditions), leveraging the
    /// multi-entry LRU cache for every sub-condition!
    pub fn search_compound(
        &mut self,
        record_order: &(impl RecordIds + ?Sized),
        records: &HashMap<String, CaptureRecord>,
        record_revs: &HashMap<String, u64>,
        content_revision: u64,
        base_scope: SearchScope,
        base_query: &str,
        base_mode: SearchMode,
        extra_conditions: &[SearchCondition],
    ) -> Result<SearchResult, CoreError> {
        let mut parsed_conds = Vec::with_capacity(extra_conditions.len());
        for cond in extra_conditions {
            if cond.filter.chars().count() > MAX_QUERY_CHARS {
                return Err(CoreError::Validation(
                    "Search query exceeds 1024 characters".to_string(),
                ));
            }
            if !matches!(cond.joiner.as_str(), "and" | "or") {
                return Err(CoreError::Validation(
                    "Invalid search condition joiner".to_string(),
                ));
            }
            parsed_conds.push((
                cond.joiner.as_str(),
                SearchScope::parse(&cond.scope)?,
                SearchMode::parse(&cond.mode)?,
                cond.filter.as_str(),
            ));
        }

        let base_res = self.search(
            record_order,
            records,
            record_revs,
            content_revision,
            base_scope,
            base_query,
            base_mode,
        )?;
        if parsed_conds.is_empty() {
            return Ok(base_res);
        }

        let base_set: HashSet<String> = base_res.ids.into_iter().collect();
        let mut extra_sets = Vec::with_capacity(parsed_conds.len());
        let mut any_incomplete = base_res.incomplete;

        for &(_, scope, mode, query) in &parsed_conds {
            if query.is_empty() {
                extra_sets.push(HashSet::new());
                continue;
            }
            let res = self.search(
                record_order,
                records,
                record_revs,
                content_revision,
                scope,
                query,
                mode,
            )?;
            any_incomplete |= res.incomplete;
            extra_sets.push(res.ids.into_iter().collect());
        }

        let mut combined_inputs: Vec<(&str, &HashSet<String>, &str)> =
            Vec::with_capacity(1 + parsed_conds.len());
        combined_inputs.push(("and", &base_set, base_query));
        for (idx, &(joiner, _, _, query)) in parsed_conds.iter().enumerate() {
            combined_inputs.push((joiner, &extra_sets[idx], query));
        }

        let ordered_ids: Vec<String> = record_order
            .each_id()
            .filter(|id| records.contains_key(*id))
            .cloned()
            .collect();
        let ids = combine_condition_matches(&ordered_ids, &combined_inputs);
        Ok(SearchResult {
            ids,
            incomplete: any_incomplete,
            warning: if any_incomplete {
                Some(SEARCH_WARNING.to_string())
            } else {
                None
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SseEvent;

    fn sample_records() -> (
        Vec<String>,
        HashMap<String, CaptureRecord>,
        HashMap<String, u64>,
    ) {
        let one = CaptureRecord {
            id: "one".to_string(),
            kind: "request".to_string(),
            url: "https://example.test/search/sse".to_string(),
            method: "GET".to_string(),
            started_at: 100.0,
            state: "pending".to_string(),
            event_count: 1,
            events: vec![SseEvent {
                event: Some("delta".to_string()),
                data: Some("event-data".to_string()),
                id: Some("event-id".to_string()),
                retry: Some(321),
                raw: None,
                raw_base64: None,
                dispatch: Some(true),
                sequence: 1,
                received_at: None,
                gap_ms: None,
                forwarded: None,
                forwarded_at: None,
                processed_at: None,
                timing_deferred: None,
                extra: Default::default(),
            }],
            request: Some(HttpMessage {
                headers: vec![("X-Request".to_string(), "request-header".to_string())],
                body: "Straße request-body".to_string(),
                body_base64: "hidden-base64".to_string(),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                status_code: Some(201),
                headers: vec![("X-Response".to_string(), "response-header".to_string())],
                body: "response-body".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let opaque = CaptureRecord {
            id: "opaque".to_string(),
            kind: "tunnel".to_string(),
            url: "opaque.test:443".to_string(),
            method: "CONNECT".to_string(),
            started_at: 101.0,
            state: "pending".to_string(),
            ..Default::default()
        };
        let order = vec!["one".to_string(), "opaque".to_string()];
        let mut map = HashMap::new();
        map.insert("one".to_string(), one);
        map.insert("opaque".to_string(), opaque);
        let mut revs = HashMap::new();
        revs.insert("one".to_string(), 1);
        revs.insert("opaque".to_string(), 1);
        (order, map, revs)
    }

    #[test]
    fn scopes_casefold_modes_and_not_contains_quirk() {
        let (order, map, revs) = sample_records();
        let mut cache = SearchCache::default();

        // `Straße` matches `STRASSE` via Unicode casefold!
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Request,
                    "STRASSE",
                    SearchMode::Contains
                )
                .unwrap()
                .ids,
            vec!["one"]
        );
        // Scope isolation
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Response,
                    "request-body",
                    SearchMode::Contains
                )
                .unwrap()
                .ids,
            Vec::<String>::new()
        );
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Request,
                    "hidden-base64",
                    SearchMode::Contains
                )
                .unwrap()
                .ids,
            Vec::<String>::new()
        );
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Event,
                    "321",
                    SearchMode::Contains
                )
                .unwrap()
                .ids,
            vec!["one"]
        );
        // Granular scopes
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::ResponseHeaders,
                    "response-header",
                    SearchMode::Contains
                )
                .unwrap()
                .ids,
            vec!["one"]
        );
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::All,
                    "event-data",
                    SearchMode::Contains
                )
                .unwrap()
                .ids,
            vec!["one"]
        );
        // Wildcard & empty query
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Url,
                    "*EXAMPLE.TEST/*/ss?",
                    SearchMode::Wildcard
                )
                .unwrap()
                .ids,
            vec!["one"]
        );
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Event,
                    "",
                    SearchMode::Contains
                )
                .unwrap()
                .ids,
            vec!["one", "opaque"]
        );
        // `not_contains` skips `opaque` because `opaque` has no texts in `response` scope!
        assert_eq!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Response,
                    "absent",
                    SearchMode::NotContains
                )
                .unwrap()
                .ids,
            vec!["one"]
        );
    }

    #[test]
    fn incomplete_content_warning_and_multi_entry_lru_cache_no_churn() {
        let (order, mut map, mut revs) = sample_records();
        map.get_mut("one")
            .unwrap()
            .response
            .as_mut()
            .unwrap()
            .body_unavailable = Some(true);
        map.get_mut("one")
            .unwrap()
            .response
            .as_mut()
            .unwrap()
            .body_preview = Some("retained-preview".to_string());

        let mut cache = SearchCache::new(4);
        let res = cache
            .search(
                &order,
                &map,
                &revs,
                1,
                SearchScope::Response,
                "retained-preview",
                SearchMode::Contains,
            )
            .unwrap();
        assert_eq!(res.ids, vec!["one"]);
        assert!(res.incomplete);
        assert_eq!(res.warning.as_deref(), Some(SEARCH_WARNING));
        assert!(
            cache
                .search(
                    &order,
                    &map,
                    &revs,
                    1,
                    SearchScope::Response,
                    "absent",
                    SearchMode::NotContains
                )
                .unwrap()
                .ids
                .is_empty()
        );

        // Alternating queries stay hot in multi-entry LRU cache without re-evaluating
        cache.evaluations = 0;
        let _ = cache
            .search(
                &order,
                &map,
                &revs,
                1,
                SearchScope::Url,
                "example",
                SearchMode::Contains,
            )
            .unwrap();
        let evals_first = cache.evaluations;
        assert_eq!(evals_first, 2);
        let _ = cache
            .search(
                &order,
                &map,
                &revs,
                1,
                SearchScope::Response,
                "retained-preview",
                SearchMode::Contains,
            )
            .unwrap();
        let _ = cache
            .search(
                &order,
                &map,
                &revs,
                1,
                SearchScope::Url,
                "example",
                SearchMode::Contains,
            )
            .unwrap();
        assert_eq!(cache.evaluations, evals_first);

        // Mutating only `one` re-checks ONLY `one` when content_revision bumps
        map.get_mut("one").unwrap().url.push_str("?changed");
        *revs.get_mut("one").unwrap() = 2;
        cache.evaluations = 0;
        let _ = cache
            .search(
                &order,
                &map,
                &revs,
                2,
                SearchScope::Url,
                "example",
                SearchMode::Contains,
            )
            .unwrap();
        assert_eq!(cache.evaluations, 1);
    }

    #[test]
    fn compound_and_or_precedence() {
        let (order, map, revs) = sample_records();
        let mut cache = SearchCache::default();
        // `url contains "nope"` OR (`url contains "opaque"` AND `url ends_with ":443"`)
        let conds = vec![
            SearchCondition {
                joiner: "or".to_string(),
                scope: "url".to_string(),
                mode: "contains".to_string(),
                filter: "opaque".to_string(),
            },
            SearchCondition {
                joiner: "and".to_string(),
                scope: "url".to_string(),
                mode: "ends_with".to_string(),
                filter: ":443".to_string(),
            },
        ];
        let res = cache
            .search_compound(
                &order,
                &map,
                &revs,
                1,
                SearchScope::Url,
                "nope",
                SearchMode::Contains,
                &conds,
            )
            .unwrap();
        assert_eq!(res.ids, vec!["opaque"]);
    }
}
