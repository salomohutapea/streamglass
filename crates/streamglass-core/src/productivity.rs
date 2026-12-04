//! 1-to-1 port of `backend/productivity.py`:
//! JSONPath parser/evaluator (32-step and 10,000-result limits), 4 MiB JSON analysis budget,
//! correlation & journey grouping, assertions (`first-data`, `required-field`,
//! `duplicate-event-id`, `terminal-event`), saved filter matching, and capture notes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::lan_guard::fnmatch_case;
use crate::models::{
    CaptureRecord, CoreError, ENDED_STATES, ProductivityConfig, SavedFilter, validate_json_path,
};
use crate::search::{SearchMode, SearchScope, evaluate_compound};

pub const MAX_ANALYSIS_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_JSONPATH_STEPS: usize = 32;
pub const MAX_JSONPATH_RESULTS: usize = 10_000;
pub const MAX_ANALYSIS_EVENTS: usize = 1000;

static JSON_PATH_STEP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^(\.([A-Za-z_$][\w$-]*|\*)|\[(\d+|\*|"(?:[^"\\]|\\.)*"|'[^']*')\])"#)
        .expect("JSONPath step pattern must compile")
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonPathToken {
    Key(String),
    Index(usize),
    Wildcard,
}

/// Parse a JSONPath expression matching `productivity.py:21-45`.
pub fn parse_json_path(path: &str) -> Result<Vec<JsonPathToken>, CoreError> {
    validate_json_path(path)?;
    let mut tokens = Vec::new();
    let mut pos = 1usize;
    while pos < path.len() {
        let Some(caps) = JSON_PATH_STEP.captures(&path[pos..]) else {
            return Err(CoreError::Validation(
                "Use JSONPath fields, quoted keys, array indexes, and [*]; filters and recursive descent are unsupported".to_string(),
            ));
        };
        let full_match = caps
            .get(0)
            .expect("capture group zero contains the full step");
        let token = if let Some(field) = caps.get(2) {
            let s = field.as_str();
            if s == "*" {
                JsonPathToken::Wildcard
            } else {
                JsonPathToken::Key(s.to_string())
            }
        } else if let Some(bracket) = caps.get(3) {
            let b = bracket.as_str();
            if b == "*" {
                JsonPathToken::Wildcard
            } else if b.bytes().all(|c| c.is_ascii_digit()) {
                let idx = b.parse::<usize>().map_err(|_| {
                    CoreError::Validation("Invalid JSONPath array index".to_string())
                })?;
                JsonPathToken::Index(idx)
            } else if b.starts_with('"') {
                let key: String = serde_json::from_str(b).map_err(|_| {
                    CoreError::Validation("Invalid JSONPath quoted key".to_string())
                })?;
                JsonPathToken::Key(key)
            } else {
                // Single-quoted key
                JsonPathToken::Key(b[1..b.len() - 1].to_string())
            }
        } else {
            return Err(CoreError::Validation("Invalid JSONPath".to_string()));
        };
        tokens.push(token);
        if tokens.len() > MAX_JSONPATH_STEPS {
            return Err(CoreError::Validation(
                "JSONPath has more than 32 steps".to_string(),
            ));
        }
        pos += full_match.end();
    }
    Ok(tokens)
}

/// Evaluate pre-parsed JSONPath tokens against a JSON document (`productivity.py:52-66`).
pub fn select_tokens(value: &Value, tokens: &[JsonPathToken]) -> Result<Vec<Value>, CoreError> {
    let mut values = vec![value.clone()];
    for token in tokens {
        let mut result = Vec::new();
        for item in values {
            let remaining = (MAX_JSONPATH_RESULTS + 1).saturating_sub(result.len());
            match token {
                JsonPathToken::Wildcard => match item {
                    Value::Object(map) => {
                        result.extend(map.into_values().take(remaining));
                    }
                    Value::Array(arr) => {
                        result.extend(arr.into_iter().take(remaining));
                    }
                    _ => {}
                },
                JsonPathToken::Key(key) => {
                    if let Value::Object(mut map) = item
                        && let Some(found) = map.remove(key)
                    {
                        result.push(found);
                    }
                }
                JsonPathToken::Index(idx) => {
                    if let Value::Array(mut arr) = item
                        && *idx < arr.len()
                    {
                        result.push(arr.swap_remove(*idx));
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

/// Parse and evaluate a JSONPath expression (`productivity.py:48-49`).
pub fn select_json_path(value: &Value, path: &str) -> Result<Vec<Value>, CoreError> {
    let tokens = parse_json_path(path)?;
    select_tokens(value, &tokens)
}

/// Parsed JSON documents extracted from a capture under the 4 MiB analysis budget.
#[derive(Debug, Clone, Default)]
pub struct ExtractedDocuments {
    pub request: Vec<(Value, Option<f64>)>,
    pub response: Vec<(Value, Option<f64>)>,
    pub event: Vec<(Value, Option<f64>)>,
}

impl ExtractedDocuments {
    pub fn by_source(&self, source: &str) -> &[(Value, Option<f64>)] {
        match source {
            "request" => &self.request,
            "response" => &self.response,
            "event" => &self.event,
            _ => &[],
        }
    }
}

fn push_unique_warning(warnings: &mut Vec<String>, warning: String) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

fn parse_analysis_body(
    body: &str,
    source: &str,
    remaining: &mut usize,
    warnings: &mut Vec<String>,
) -> Option<Value> {
    if body.is_empty() {
        return None;
    }
    if body.len() > *remaining {
        push_unique_warning(
            warnings,
            "Analysis reached its 4 MiB JSON budget; some values are unknown.".to_string(),
        );
        return None;
    }
    *remaining -= body.len();
    match serde_json::from_str::<Value>(body) {
        Ok(val) => Some(val),
        Err(_) => {
            push_unique_warning(warnings, format!("{source} body is not supported JSON."));
            None
        }
    }
}

/// Parse request, response, and up to 1000 event JSON payloads within a 4 MiB budget (`productivity.py:205-240`).
pub fn extract_documents(record: &CaptureRecord) -> (ExtractedDocuments, Vec<String>) {
    let mut remaining = MAX_ANALYSIS_BYTES;
    let mut docs = ExtractedDocuments::default();
    let mut warnings = Vec::new();

    if let Some(req) = &record.request {
        if req.body_unavailable.unwrap_or(false) {
            push_unique_warning(
                &mut warnings,
                "request body was not fully retained.".to_string(),
            );
        } else if let Some(val) =
            parse_analysis_body(&req.body, "request", &mut remaining, &mut warnings)
        {
            docs.request.push((val, Some(record.started_at)));
        }
    }
    if let Some(resp) = &record.response {
        if resp.body_unavailable.unwrap_or(false) {
            push_unique_warning(
                &mut warnings,
                "response body was not fully retained.".to_string(),
            );
        } else if let Some(val) =
            parse_analysis_body(&resp.body, "response", &mut remaining, &mut warnings)
        {
            docs.response.push((val, Some(record.started_at)));
        }
    }

    if record
        .capture_warning
        .as_deref()
        .is_some_and(|w| !w.is_empty())
        || record.events.len() < record.event_count as usize
        || record.events.len() > MAX_ANALYSIS_EVENTS
    {
        push_unique_warning(
            &mut warnings,
            "SSE analysis does not include all observed events.".to_string(),
        );
    }

    for ev in record.events.iter().take(MAX_ANALYSIS_EVENTS) {
        if let Some(data) = ev.data.as_deref()
            && let Some(val) = parse_analysis_body(data, "event", &mut remaining, &mut warnings)
        {
            docs.event.push((val, ev.processed_at.or(ev.received_at)));
        }
    }

    (docs, warnings)
}

/// Extracted correlation and assertion facts cached per capture (`productivity.py:243-278`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordFacts {
    pub correlations: Vec<String>,
    pub first_inventory_at: Option<f64>,
    pub first_data_at: Option<f64>,
    #[serde(skip_serializing)]
    pub required: HashMap<String, bool>,
    pub warnings: Vec<String>,
}

fn is_python_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                true
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn extract_correlation_scalar(val: &Value) -> Option<String> {
    let text = match val {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                return None;
            }
        }
        _ => return None,
    };
    if text.chars().count() <= 256 {
        Some(text)
    } else {
        None
    }
}

/// Extract correlation IDs, `firstInventoryAt`, `firstDataAt`, and required-field checks
/// (`productivity.py:243-278`).
pub fn compute_facts(record: &CaptureRecord, config: &ProductivityConfig) -> RecordFacts {
    let (docs, mut warnings) = extract_documents(record);

    let select_source = |source: &str, path: &str, warn_out: &mut Vec<String>| -> Vec<Value> {
        let mut collected = Vec::new();
        for (body, _) in docs.by_source(source) {
            match select_json_path(body, path) {
                Ok(items) => collected.extend(items),
                Err(err) => {
                    push_unique_warning(warn_out, err.to_string());
                }
            }
        }
        collected
    };

    let mut correlations = HashSet::new();
    for source in ["request", "response", "event"] {
        for path in &config.journey.paths {
            for val in select_source(source, path, &mut warnings) {
                if let Some(s) = extract_correlation_scalar(&val) {
                    correlations.insert(s);
                }
            }
        }
    }

    let header_names: Vec<String> = config
        .journey
        .headers
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .collect();
    for msg in [&record.request, &record.response].into_iter().flatten() {
        for (name, value) in &msg.headers {
            if !value.is_empty()
                && value.chars().count() <= 256
                && header_names.iter().any(|h| h == &name.to_ascii_lowercase())
            {
                correlations.insert(value.clone());
            }
        }
    }

    let mut sorted_correlations: Vec<String> = correlations.into_iter().collect();
    sorted_correlations.sort();
    sorted_correlations.truncate(50);

    let mut first_inventory_at = None;
    if !config.journey.inventory_path.is_empty() {
        for (body, at) in &docs.event {
            match select_json_path(body, &config.journey.inventory_path) {
                Ok(items) => {
                    if items.iter().any(is_python_truthy) {
                        first_inventory_at = *at;
                        break;
                    }
                }
                Err(err) => {
                    push_unique_warning(&mut warnings, err.to_string());
                    break;
                }
            }
        }
    }

    let first_data_at = record
        .events
        .iter()
        .take(MAX_ANALYSIS_EVENTS)
        .find(|ev| ev.event.as_deref() == Some("data") && ev.forwarded != Some(false))
        .and_then(|ev| ev.processed_at.or(ev.received_at));

    let mut required = HashMap::new();
    for rule in &config.assertions {
        if rule.kind == "required-field" {
            let exists = !select_source(&rule.source, &rule.path, &mut warnings).is_empty();
            required.insert(rule.id.clone(), exists);
        }
    }

    RecordFacts {
        correlations: sorted_correlations,
        first_inventory_at,
        first_data_at,
        required,
        warnings,
    }
}

/// Evaluation result for a single assertion rule against a capture record (`productivity.py:328`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssertionResult {
    pub id: String,
    pub name: String,
    pub result: String,
    pub message: String,
}

/// Evaluate all enabled matching assertions for `record` (`productivity.py:281-329`).
pub fn evaluate_assertions(
    record: &CaptureRecord,
    config: &ProductivityConfig,
    fact: &RecordFacts,
    now_secs: f64,
) -> Vec<AssertionResult> {
    let mut output = Vec::new();
    let complete = ENDED_STATES.contains(&record.state.as_str());
    let events: Vec<_> = record.events.iter().take(MAX_ANALYSIS_EVENTS).collect();
    let is_sse = record.is_sse.unwrap_or(false) || record.sse_diagnostics.is_some();
    let history_gap = record
        .capture_warning
        .as_deref()
        .is_some_and(|w| !w.is_empty())
        || record.events.len() < record.event_count as usize
        || record.events.len() > MAX_ANALYSIS_EVENTS;

    for rule in &config.assertions {
        if !rule.enabled
            || (rule.method != "*" && !rule.method.eq_ignore_ascii_case(&record.method))
            || !fnmatch_case(&rule.pattern, &record.url)
        {
            continue;
        }
        if rule.kind != "required-field" && !is_sse {
            continue;
        }

        let mut result = "pending".to_string();
        let mut message = "Waiting for matching content".to_string();

        match rule.kind.as_str() {
            "required-field" => {
                if fact.required.get(&rule.id).copied().unwrap_or(false) {
                    result = "pass".to_string();
                    message = "Field exists".to_string();
                } else if !fact.warnings.is_empty() {
                    result = "unknown".to_string();
                    message = "Complete JSON content is unavailable".to_string();
                } else if complete || rule.source == "request" {
                    result = "fail".to_string();
                    message = "Required field is missing".to_string();
                }
            }
            "duplicate-event-id" => {
                let mut seen = HashSet::new();
                let mut duplicate: Option<&str> = None;
                for ev in &events {
                    if let Some(id) = ev.id.as_deref()
                        && !id.is_empty()
                        && !seen.insert(id)
                    {
                        duplicate = Some(id);
                        break;
                    }
                }
                if let Some(dup) = duplicate {
                    let prefix: String = dup.chars().take(128).collect();
                    result = "fail".to_string();
                    message = format!("Repeated explicit event ID: {prefix}");
                } else if history_gap {
                    result = "unknown".to_string();
                    message = "Event history is incomplete".to_string();
                } else if complete {
                    result = "pass".to_string();
                    message = "No repeated explicit event IDs".to_string();
                }
            }
            _ => {
                // `first-data` and `terminal-event`
                let found = events.iter().find(|ev| {
                    ev.event.as_deref() == Some(rule.event_name.as_str())
                        && ev.forwarded != Some(false)
                });
                let start = record
                    .sse_diagnostics
                    .as_ref()
                    .and_then(|d| d.headers_at)
                    .filter(|&t| t != 0.0)
                    .unwrap_or(record.started_at);

                if let Some(ev) = found {
                    let at = ev.processed_at;
                    if rule.kind == "first-data"
                        && (at.is_none() || ev.timing_deferred.unwrap_or(false))
                    {
                        result = "unknown".to_string();
                        message =
                            "Post-rule event timing is unavailable or transport scheduling is deferred"
                                .to_string();
                    } else {
                        let elapsed = ((at.unwrap_or(start) - start) * 1000.0).max(0.0);
                        let late = rule.kind == "first-data" && elapsed > rule.timeout_ms as f64;
                        if late && history_gap {
                            result = "unknown".to_string();
                            message = "Earlier event history is incomplete".to_string();
                        } else if late {
                            result = "fail".to_string();
                            message = format!(
                                "First {} processed after {:.0} ms",
                                rule.event_name, elapsed
                            );
                        } else {
                            result = "pass".to_string();
                            message = format!("Observed {}", rule.event_name);
                        }
                    }
                } else if history_gap {
                    result = "unknown".to_string();
                    message = "Event history is incomplete".to_string();
                } else if complete
                    || (rule.kind == "first-data"
                        && (now_secs - start) * 1000.0 >= rule.timeout_ms as f64)
                {
                    result = "fail".to_string();
                    message = if rule.kind == "first-data" {
                        format!("No {} event within {} ms", rule.event_name, rule.timeout_ms)
                    } else {
                        format!("No {} event before the stream ended", rule.event_name)
                    };
                }
            }
        }

        output.push(AssertionResult {
            id: rule.id.clone(),
            name: rule.name.clone(),
            result,
            message,
        });
    }

    output
}

/// Complete analysis row matching `GET /api/analysis` (`productivity.py:332-339`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordAnalysis {
    pub id: String,
    pub correlations: Vec<String>,
    pub first_inventory_at: Option<f64>,
    pub first_data_at: Option<f64>,
    pub warnings: Vec<String>,
    pub fields: Vec<Value>,
    pub assertions: Vec<AssertionResult>,
}

/// Correlated group of captures sharing a journey correlation ID.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JourneyCluster {
    pub correlation_id: String,
    pub record_ids: Vec<String>,
    pub started_at: f64,
    pub first_inventory_at: Option<f64>,
    pub first_data_at: Option<f64>,
}

/// Group captures by their correlated IDs (`facts().correlations`), sorted chronologically.
pub fn group_journeys(
    records: &[&CaptureRecord],
    config: &ProductivityConfig,
) -> Vec<JourneyCluster> {
    let mut by_corr: BTreeMap<String, Vec<(&CaptureRecord, RecordFacts)>> = BTreeMap::new();
    for &rec in records {
        let fact = compute_facts(rec, config);
        for corr in &fact.correlations {
            by_corr
                .entry(corr.clone())
                .or_default()
                .push((rec, fact.clone()));
        }
    }

    let mut clusters: Vec<JourneyCluster> = by_corr
        .into_iter()
        .map(|(correlation_id, mut members)| {
            members.sort_by(|a, b| {
                a.0.started_at
                    .total_cmp(&b.0.started_at)
                    .then_with(|| a.0.id.cmp(&b.0.id))
            });
            let started_at = members[0].0.started_at;
            let first_inventory_at = members
                .iter()
                .filter_map(|(_, f)| f.first_inventory_at)
                .min_by(f64::total_cmp);
            let first_data_at = members
                .iter()
                .filter_map(|(_, f)| f.first_data_at)
                .min_by(f64::total_cmp);
            let record_ids = members.into_iter().map(|(r, _)| r.id.clone()).collect();
            JourneyCluster {
                correlation_id,
                record_ids,
                started_at,
                first_inventory_at,
                first_data_at,
            }
        })
        .collect();

    clusters.sort_by(|a, b| {
        a.started_at
            .total_cmp(&b.started_at)
            .then_with(|| a.correlation_id.cmp(&b.correlation_id))
    });
    clusters
}

/// Classify a response content-type string into one of Streamglass's saved-filter content-type
/// buckets (`json`, `form`, `xml`, `js`, `css`, `document`, `media`, `other`).
pub fn classify_content_type(media_type: &str) -> &'static str {
    let ct = media_type.to_ascii_lowercase();
    if ct.contains("json") {
        "json"
    } else if ct.contains("x-www-form-urlencoded") || ct.contains("multipart/form-data") {
        "form"
    } else if ct.contains("xml") {
        "xml"
    } else if ct.contains("javascript") || ct.contains("ecmascript") {
        "js"
    } else if ct.contains("text/css") {
        "css"
    } else if ct.contains("text/html") || ct.contains("text/plain") || ct.contains("text/markdown")
    {
        "document"
    } else if ct.starts_with("image/")
        || ct.starts_with("audio/")
        || ct.starts_with("video/")
        || ct.starts_with("font/")
    {
        "media"
    } else {
        "other"
    }
}

/// Filter a slice of records according to a [`SavedFilter`] (`protocols`, `statuses`, `device`,
/// `application`, `library`, `contentTypes`, plus `filter` and compound `conditions`).
pub fn apply_saved_filter(
    records: &[&CaptureRecord],
    filter: &SavedFilter,
) -> Result<Vec<String>, CoreError> {
    let base_scope = SearchScope::parse(&filter.scope)?;
    let base_mode = SearchMode::parse(&filter.mode)?;
    let conds = filter.conditions.as_deref().unwrap_or(&[]);
    let search_res = evaluate_compound(records, base_scope, &filter.filter, base_mode, conds)?;
    let text_matched: HashSet<String> = search_res.ids.into_iter().collect();

    let mut out = Vec::new();
    for &rec in records {
        if !text_matched.contains(&rec.id) {
            continue;
        }
        match filter.library.as_str() {
            "sse" if !rec.is_sse_record() => continue,
            "pinned" if !rec.is_pinned() => continue,
            "saved" if !rec.is_saved() => continue,
            _ => {}
        }
        if filter.device != "all" && rec.effective_device() != filter.device {
            continue;
        }
        if let Some(app_filter) = &filter.application {
            let app_id = rec.application.as_ref().and_then(|a| a.id.as_deref());
            if app_id != Some(app_filter.as_str()) {
                continue;
            }
        }
        if !filter.protocols.is_empty() {
            let proto = if rec.is_sse_record() {
                "SSE"
            } else if rec.url.starts_with("https://") || rec.ssl_inspected == Some(true) {
                "HTTPS"
            } else {
                "HTTP"
            };
            if !filter.protocols.iter().any(|p| p == proto) {
                continue;
            }
        }
        if !filter.statuses.is_empty() {
            let class = rec
                .status_code
                .or_else(|| rec.response.as_ref().and_then(|r| r.status_code))
                .map(|c| (c / 100) as u8);
            if !class.is_some_and(|c| filter.statuses.contains(&c)) {
                continue;
            }
        }
        if let Some(types) = &filter.content_types
            && !types.is_empty()
        {
            let ct = rec.content_type("response");
            let bucket = classify_content_type(&ct);
            if !types.iter().any(|t| t == bucket) {
                continue;
            }
        }
        out.push(rec.id.clone());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        AssertionConfig, CaptureAnnotation, HttpMessage, JourneyGroup, SseDiagnostics, SseEvent,
        validate_annotation,
    };

    fn sample_capture(id: &str, started_at: f64) -> CaptureRecord {
        CaptureRecord {
            id: id.to_string(),
            kind: "request".to_string(),
            url: "https://api.example.test/initial".to_string(),
            method: "POST".to_string(),
            device: "phone".to_string(),
            started_at,
            ended_at: Some(started_at + 1.0),
            state: "complete".to_string(),
            request: Some(HttpMessage {
                url: Some("https://api.example.test/initial".to_string()),
                method: Some("POST".to_string()),
                headers: vec![("x-request-id".to_string(), "req-42".to_string())],
                body: r#"{"searchId":"search-1"}"#.to_string(),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![("content-type".to_string(), "application/json".to_string())],
                body: r#"{"context":{"searchId":"search-1"},"nullable":null}"#.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn jsonpath_quoted_keys_wildcards_and_limits() {
        let v: Value = serde_json::from_str(r#"{"a.b":[{"*":2},{"*":4}]}"#).unwrap();
        assert_eq!(
            select_json_path(&v, r#"$["a.b"][*]["*"]"#).unwrap(),
            vec![serde_json::json!(2), serde_json::json!(4)]
        );
        for bad in ["a.b", "$..secret", "$[?(@.enabled)]", "$.a[no]"] {
            assert!(parse_json_path(bad).is_err());
        }
        let big = Value::Array((0..10_001).map(|i| Value::from(i)).collect());
        assert!(select_json_path(&big, "$[*]").is_err());
    }

    #[test]
    fn assertions_deadline_duplicate_terminal_and_incomplete_unknown() {
        let mut cfg = ProductivityConfig {
            journey: JourneyGroup::default(),
            fields: vec![],
            assertions: vec![
                AssertionConfig {
                    id: "first-data".to_string(),
                    name: "first-data".to_string(),
                    enabled: true,
                    pattern: "*".to_string(),
                    method: "*".to_string(),
                    kind: "first-data".to_string(),
                    path: "$.context.searchId".to_string(),
                    source: "response".to_string(),
                    event_name: "data".to_string(),
                    timeout_ms: 500,
                },
                AssertionConfig {
                    id: "dup".to_string(),
                    name: "dup".to_string(),
                    enabled: true,
                    pattern: "*".to_string(),
                    method: "*".to_string(),
                    kind: "duplicate-event-id".to_string(),
                    path: String::new(),
                    source: "event".to_string(),
                    event_name: String::new(),
                    timeout_ms: 500,
                },
                AssertionConfig {
                    id: "term".to_string(),
                    name: "term".to_string(),
                    enabled: true,
                    pattern: "*".to_string(),
                    method: "*".to_string(),
                    kind: "terminal-event".to_string(),
                    path: String::new(),
                    source: "event".to_string(),
                    event_name: "done".to_string(),
                    timeout_ms: 500,
                },
            ],
            views: vec![],
        };

        let mut rec = sample_capture("c1", 100.0);
        rec.is_sse = Some(true);
        rec.state = "streaming".to_string();
        rec.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(100.0),
            ..Default::default()
        });
        let f = compute_facts(&rec, &cfg);
        assert_eq!(
            evaluate_assertions(&rec, &cfg, &f, 100.2)[0].result,
            "pending"
        );
        assert_eq!(evaluate_assertions(&rec, &cfg, &f, 100.6)[0].result, "fail");

        rec.state = "complete".to_string();
        rec.event_count = 2;
        rec.events = vec![
            SseEvent {
                sequence: 1,
                event: Some("data".to_string()),
                id: Some("same".to_string()),
                retry: None,
                received_at: Some(100.1),
                processed_at: Some(100.8),
                data: Some("{}".to_string()),
                raw: None,
                raw_base64: None,
                dispatch: None,
                gap_ms: None,
                forwarded: None,
                forwarded_at: None,
                timing_deferred: None,
                extra: Default::default(),
            },
            SseEvent {
                sequence: 2,
                event: Some("done".to_string()),
                id: Some("same".to_string()),
                retry: None,
                received_at: Some(100.9),
                processed_at: Some(100.9),
                data: Some("{}".to_string()),
                raw: None,
                raw_base64: None,
                dispatch: None,
                gap_ms: None,
                forwarded: None,
                forwarded_at: None,
                timing_deferred: None,
                extra: Default::default(),
            },
        ];
        let f2 = compute_facts(&rec, &cfg);
        let results: Vec<_> = evaluate_assertions(&rec, &cfg, &f2, 101.0)
            .into_iter()
            .map(|r| r.result)
            .collect();
        assert_eq!(results, vec!["fail", "fail", "pass"]);

        // Incomplete retention -> unknown
        cfg.assertions = vec![AssertionConfig {
            id: "req".to_string(),
            name: "req".to_string(),
            enabled: true,
            pattern: "*".to_string(),
            method: "*".to_string(),
            kind: "required-field".to_string(),
            path: "$.context.searchId".to_string(),
            source: "response".to_string(),
            event_name: String::new(),
            timeout_ms: 500,
        }];
        rec.response.as_mut().unwrap().body_unavailable = Some(true);
        rec.response.as_mut().unwrap().body.clear();
        let f3 = compute_facts(&rec, &cfg);
        assert_eq!(
            evaluate_assertions(&rec, &cfg, &f3, 200.0)[0].result,
            "unknown"
        );
    }

    #[test]
    fn journeys_saved_filters_and_annotations() {
        let cfg = ProductivityConfig::default();
        let r1 = sample_capture("r1", 10.0);
        let mut r2 = sample_capture("r2", 20.0);
        r2.pinned = Some(true);
        r2.response.as_mut().unwrap().status_code = Some(404);
        let clusters = group_journeys(&[&r2, &r1], &cfg);
        assert!(
            clusters
                .iter()
                .any(|c| c.correlation_id == "search-1" && c.record_ids == vec!["r1", "r2"])
        );
        assert!(
            clusters
                .iter()
                .any(|c| c.correlation_id == "req-42" && c.record_ids == vec!["r1", "r2"])
        );

        let filter = SavedFilter {
            id: "v1".to_string(),
            name: "Pinned 4xx JSON".to_string(),
            filter: "search-1".to_string(),
            scope: "response".to_string(),
            mode: "contains".to_string(),
            protocols: vec!["HTTPS".to_string()],
            statuses: vec![4],
            device: "all".to_string(),
            application: None,
            library: "pinned".to_string(),
            conditions: None,
            content_types: Some(vec!["json".to_string()]),
        };
        let matched = apply_saved_filter(&[&r1, &r2], &filter).unwrap();
        assert_eq!(matched, vec!["r2"]);

        assert!(
            validate_annotation(&CaptureAnnotation {
                note: "ok".to_string(),
                color: "amber".to_string(),
            })
            .is_ok()
        );
        assert!(
            validate_annotation(&CaptureAnnotation {
                note: "bad".to_string(),
                color: "orange".to_string(),
            })
            .is_err()
        );
    }
}
