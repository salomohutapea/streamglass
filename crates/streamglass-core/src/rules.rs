//! 1-to-1 port of `backend/traffic_rules.py`, `backend/traffic_tools.py`, and the
//! request/response/event rule pipeline in `backend/service.py`:
//! - Exact request stage precedence: user `rules` (scripts -> breakpoint gate) -> Block ->
//!   Map Local -> Map Remote -> request Rewrite -> scenario `http-error-once`.
//! - Exact response stage precedence: response Rewrite (headers/status, then bounded body) ->
//!   user `rules` (scripts -> breakpoint gate).
//! - Pause & pass-through invariant: when `capturePaused` or `passthrough` is active, rules do not
//!   match or apply, network delays are skipped/cancelled, and unsent Map Local responses/requests
//!   are restored to their originals.

use std::collections::HashSet;
use std::io::Write;

use base64::Engine as _;
use brotli::CompressorWriter as BrotliCompressorWriter;
use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::lan_guard::fnmatch_case;
use crate::large_body::{build_message_value, decode_preview};
use crate::models::{
    AppliedRule, BlockRule, CoreError, HeaderOp, HttpMessage, MAX_BODY, MAX_CAPTURE,
    MAX_REWRITE_BODY, MapLocalRule, MapRemoteRule, NetworkConditioner, RewriteRule, Rule,
    ScenarioConfig, ScriptExecutionRequest, ScriptExecutor, SseEvent,
};
use crate::scenarios::{self, ScenarioEventDecision};
use crate::timings::PauseAccumulator;

/// Mutable HTTP request representation operated on by the rule engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RuleRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub is_streamed: bool,
    pub body_unavailable: bool,
}

impl RuleRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn host(&self) -> String {
        parse_url_parts(&self.url)
            .map(|p| p.host)
            .unwrap_or_default()
    }

    pub fn scheme(&self) -> String {
        parse_url_parts(&self.url)
            .map(|p| p.scheme)
            .unwrap_or_default()
    }

    pub fn port(&self) -> u16 {
        parse_url_parts(&self.url).map(|p| p.port).unwrap_or(80)
    }

    pub fn to_http_message(&self) -> HttpMessage {
        let raw = if self.body_unavailable && self.body.is_empty() {
            None
        } else {
            Some(self.body.as_slice())
        };
        build_message_value(
            self.headers.clone(),
            raw,
            self.is_streamed,
            Some((&self.url, &self.method)),
            None,
        )
    }
}

/// Mutable HTTP response representation operated on by the rule engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RuleResponse {
    pub status_code: u16,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub is_streamed: bool,
}

impl RuleResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn to_http_message(&self) -> HttpMessage {
        build_message_value(
            self.headers.clone(),
            self.body.as_deref(),
            self.is_streamed,
            None,
            Some(self.status_code),
        )
    }
}

/// Per-flow state carried across request, responseheaders, response, and event hooks.
#[derive(Debug, Clone, Default)]
pub struct FlowRuleContext {
    pub flow_id: String,
    pub client_ip: String,
    pub passthrough: bool,
    pub original_url: Option<String>,
    pub map_local_id: Option<String>,
    pub fixture_delays: Option<Vec<u32>>,
    pub applied_rules: Vec<AppliedRule>,
    pub rewrite_headers_done: bool,
    pub response_processed: bool,
    pub is_active_sse_stream: bool,
    pub scenario: Option<ScenarioConfig>,
    pub disconnect_after_send: bool,
    pub original_request: Option<RuleRequest>,
    pub logs: Vec<Value>,
    pub pauses: PauseAccumulator,
}

impl FlowRuleContext {
    pub fn new(flow_id: impl Into<String>, client_ip: impl Into<String>) -> Self {
        Self {
            flow_id: flow_id.into(),
            client_ip: client_ip.into(),
            ..Default::default()
        }
    }

    /// URL used for rule matching: `streamglass_rule_url` (stored before Map Remote) or `request.url`.
    pub fn match_url<'a>(&'a self, req_url: &'a str) -> &'a str {
        self.original_url.as_deref().unwrap_or(req_url)
    }

    pub fn bypass_rules(&self, capture_paused: bool) -> bool {
        capture_paused || self.passthrough
    }

    pub fn note_rule(&mut self, rule_type: &str, id: &str, name: &str, detail: Option<String>) {
        self.applied_rules.push(AppliedRule {
            rule_type: rule_type.to_string(),
            id: id.to_string(),
            name: name.to_string(),
            detail: detail.filter(|d| !d.is_empty()),
        });
    }

    pub fn append_logs(&mut self, new_logs: &[Value]) {
        if new_logs.is_empty() {
            return;
        }
        self.logs.extend(new_logs.iter().take(50).cloned());
        if self.logs.len() > 200 {
            let drain = self.logs.len() - 200;
            self.logs.drain(..drain);
        }
    }
}

/// Callback trait for breakpoint gate pauses (`service.py:676-695`).
/// Implementations may block on a channel/condvar until UI/API/MCP resolves the gate or pause fires.
pub trait RuleGateHandler: Send + Sync {
    fn pause_at_gate(
        &self,
        ctx: &FlowRuleContext,
        stage: &str,
        url: &str,
        method: &str,
        matched_rules: &[String],
        value: Value,
        original: Value,
    ) -> Result<Value, CoreError>;
}

/// Outcome of the request rule stage (`service.py:998-1051`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestStageOutcome {
    /// Forward request (possibly modified by scripts/Map Remote/Rewrite) to upstream.
    ForwardUpstream,
    /// Respond immediately without contacting upstream (Block respond, Map Local, or http-error-once).
    SyntheticResponse,
    /// Close connection immediately without upstream (Block close).
    CloseConnection(String),
    /// Flow was bypassed because capture is paused or pass-through was already set.
    Passthrough,
}

/// Parsed URL components matching mitmproxy's `scheme://host[:port]/path[?query]` normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlParts {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String, // starts with `/`, includes `?query`
}

pub fn default_port_for_scheme(scheme: &str) -> u16 {
    if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    }
}

pub fn parse_url_parts(url: &str) -> Option<UrlParts> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme_lower = scheme.to_ascii_lowercase();
    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(idx) => {
            let tail = &rest[idx..];
            let p = if tail.starts_with('/') {
                tail.to_string()
            } else {
                format!("/{tail}")
            };
            (&rest[..idx], p)
        }
        None => (rest, "/".to_string()),
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if host_port.starts_with('[') {
        if let Some(end) = host_port.find(']') {
            let h = host_port[1..end].to_string();
            let p = host_port[end + 1..]
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or_else(|| default_port_for_scheme(&scheme_lower));
            (h, p)
        } else {
            return None;
        }
    } else if let Some((h, p_str)) = host_port.rsplit_once(':')
        && let Ok(p) = p_str.parse::<u16>()
    {
        (h.to_string(), p)
    } else {
        (
            host_port.to_string(),
            default_port_for_scheme(&scheme_lower),
        )
    };
    Some(UrlParts {
        scheme: scheme_lower,
        host,
        port,
        path,
    })
}

pub fn format_url_parts(parts: &UrlParts) -> String {
    let default_port = default_port_for_scheme(&parts.scheme);
    let formatted_host = if parts.host.contains(':') {
        format!("[{}]", parts.host)
    } else {
        parts.host.clone()
    };
    let authority = if parts.port == default_port {
        formatted_host
    } else {
        format!("{formatted_host}:{}", parts.port)
    };
    let path = if parts.path.starts_with('/') {
        parts.path.as_str()
    } else {
        "/"
    };
    format!("{}://{}{}", parts.scheme, authority, path)
}

/// Match wildcard URL and method (`traffic_rules.py:133-134` & `service.py:609`).
pub fn matches_pattern_method(
    enabled: bool,
    rule_method: &str,
    rule_pattern: &str,
    req_method: &str,
    match_url: &str,
) -> bool {
    if !enabled {
        return false;
    }
    let method_ok = rule_method.is_empty()
        || rule_method == "*"
        || rule_method.eq_ignore_ascii_case(req_method);
    method_ok && fnmatch_case(rule_pattern, match_url)
}

fn user_rule_applies(rule: &Rule, stage: &str, req_method: &str, match_url: &str) -> bool {
    rule.is_enabled()
        && rule.stages.iter().any(|s| s == stage)
        && matches_pattern_method(true, &rule.method, &rule.pattern, req_method, match_url)
}

/// Return matching user `rules` in stored (folder-tree) order for `stage` (`service.py:606-609`).
pub fn matching_user_rules<'a>(
    rules: &'a [Rule],
    capture_paused: bool,
    ctx: &FlowRuleContext,
    stage: &str,
    req_method: &str,
    req_url: &str,
) -> Vec<&'a Rule> {
    if ctx.bypass_rules(capture_paused) {
        return Vec::new();
    }
    let match_url = ctx.match_url(req_url);
    rules
        .iter()
        .filter(|rule| user_rule_applies(rule, stage, req_method, match_url))
        .collect()
}

/// True when [`matching_user_rules`] would return at least one rule, without allocating.
///
/// Callers use it to skip the whole script/breakpoint machinery (the HTTP message build, the JSON
/// round trip and the blocking-pool hop) for a flow that no user rule can touch.
pub fn user_rules_match(
    rules: &[Rule],
    capture_paused: bool,
    ctx: &FlowRuleContext,
    stage: &str,
    req_method: &str,
    req_url: &str,
) -> bool {
    if ctx.bypass_rules(capture_paused) || rules.is_empty() {
        return false;
    }
    let match_url = ctx.match_url(req_url);
    rules
        .iter()
        .any(|rule| user_rule_applies(rule, stage, req_method, match_url))
}

/// Check if an enabled Block rule matches so request upload buffering must be bounded (`traffic_rules.py:141-143`).
pub fn needs_request_buffer(
    block_rules: &[BlockRule],
    capture_paused: bool,
    ctx: &FlowRuleContext,
    req_method: &str,
    req_url: &str,
) -> bool {
    !ctx.bypass_rules(capture_paused)
        && first_block_rule(block_rules, ctx.match_url(req_url), req_method).is_some()
}

/// Enforce the 8 MiB request upload cap at `requestheaders` when Map Local or Block rules may inspect/reply (`service.py:981-992`).
pub fn check_request_upload_limit(
    map_local_rules: &[MapLocalRule],
    block_rules: &[BlockRule],
    capture_paused: bool,
    ctx: &FlowRuleContext,
    req_method: &str,
    req_url: &str,
    headers: &[(String, String)],
) -> Option<(u16, String)> {
    if ctx.bypass_rules(capture_paused) {
        return None;
    }
    let map_local_active = map_local_rules.iter().any(|r| r.enabled);
    let block_needed = needs_request_buffer(block_rules, capture_paused, ctx, req_method, req_url);
    if !map_local_active && !block_needed {
        return None;
    }
    let len_header = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.trim())
        .unwrap_or("");
    if !len_header.is_empty()
        && len_header.bytes().all(|b| b.is_ascii_digit())
        && let Ok(len) = len_header.parse::<usize>()
        && len > MAX_BODY
    {
        let prefix = if map_local_active {
            "Map Local"
        } else {
            "Block rules"
        };
        return Some((
            413,
            format!(
                "{prefix} require request uploads of at most 8 MiB; no upstream request was sent."
            ),
        ));
    }
    None
}

/// Evaluate network conditioner matching for a flow (`traffic_tools.py:77-85`).
pub fn network_for<'a>(
    network: &'a NetworkConditioner,
    capture_paused: bool,
    ctx: &FlowRuleContext,
    host: &str,
) -> Option<&'a NetworkConditioner> {
    if ctx.bypass_rules(capture_paused) || !network.enabled {
        return None;
    }
    if !fnmatch_case(
        &network.host_pattern.to_ascii_lowercase(),
        &host.to_ascii_lowercase(),
    ) {
        return None;
    }
    if !network.device_id.is_empty() && network.device_id != ctx.client_ip {
        return None;
    }
    Some(network)
}

fn first_block_rule<'a>(
    rules: &'a [BlockRule],
    match_url: &str,
    req_method: &str,
) -> Option<&'a BlockRule> {
    rules
        .iter()
        .find(|r| matches_pattern_method(r.enabled, &r.method, &r.pattern, req_method, match_url))
}

fn first_map_local_rule<'a>(
    rules: &'a [MapLocalRule],
    match_url: &str,
    req_method: &str,
) -> Option<&'a MapLocalRule> {
    rules
        .iter()
        .find(|r| matches_pattern_method(r.enabled, &r.method, &r.pattern, req_method, match_url))
}

fn first_map_remote_rule<'a>(
    rules: &'a [MapRemoteRule],
    match_url: &str,
    req_method: &str,
) -> Option<&'a MapRemoteRule> {
    rules
        .iter()
        .find(|r| matches_pattern_method(r.enabled, &r.method, &r.pattern, req_method, match_url))
}

fn set_header_case_insensitive(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    let mut replaced = false;
    headers.retain_mut(|(k, v)| {
        if k.eq_ignore_ascii_case(name) {
            if !replaced {
                *v = value.clone();
                replaced = true;
                true
            } else {
                false
            }
        } else {
            true
        }
    });
    if !replaced {
        headers.push((name.to_string(), value));
    }
}

fn remove_header_case_insensitive(headers: &mut Vec<(String, String)>, name: &str) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
}

pub fn apply_header_ops(headers: &mut Vec<(String, String)>, ops: &[HeaderOp]) {
    for op in ops {
        if op.op == "remove" {
            remove_header_case_insensitive(headers, &op.name);
        } else if let Some(val) = &op.value {
            set_header_case_insensitive(headers, &op.name, val.clone());
        }
    }
}

/// Remap request path along segment boundaries (`traffic_rules.py:180-189`).
pub fn remap_path(path: &str, path_from: Option<&str>, path_to: Option<&str>) -> String {
    let Some(source) = path_from.filter(|s| !s.is_empty()) else {
        return path.to_string();
    };
    let (base, separator, query) = match path.find('?') {
        Some(idx) => (&path[..idx], "?", &path[idx + 1..]),
        None => (path, "", ""),
    };
    let prefix = source.trim_end_matches('/');
    if !prefix.is_empty() && base != prefix && !base.starts_with(&format!("{prefix}/")) {
        return path.to_string();
    }
    let to_prefix = path_to.unwrap_or("").trim_end_matches('/');
    let suffix = &base[prefix.len()..];
    let combined = format!("{to_prefix}{suffix}");
    let new_base = if combined.is_empty() { "/" } else { &combined };
    format!("{new_base}{separator}{query}")
}

/// Apply the first matching Block rule (`traffic_rules.py:161-177`).
/// Returns `Some(Ok(response))` for `"respond"`, `Some(Err(reason))` for `"close"`, or `None`.
pub fn block_request(
    block_rules: &[BlockRule],
    capture_paused: bool,
    ctx: &mut FlowRuleContext,
    req: &RuleRequest,
) -> Option<Result<RuleResponse, String>> {
    if ctx.bypass_rules(capture_paused) {
        return None;
    }
    let rule = first_block_rule(block_rules, ctx.match_url(&req.url), &req.method)?;
    let detail = if rule.action == "respond" {
        rule.status_code.to_string()
    } else {
        "connection closed".to_string()
    };
    ctx.note_rule("block", &rule.id, &rule.name, Some(detail));
    if rule.action == "close" {
        return Some(Err(format!(
            "Connection closed by Block rule {}",
            rule.name
        )));
    }
    let body = if req.method.eq_ignore_ascii_case("HEAD") {
        Vec::new()
    } else {
        rule.body.as_deref().unwrap_or("").as_bytes().to_vec()
    };
    ctx.map_local_id = Some(format!("block:{}", rule.id));
    Some(Ok(RuleResponse {
        status_code: rule.status_code,
        headers: vec![(
            "content-type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        )],
        body: Some(body),
        is_streamed: false,
    }))
}

/// Apply the first matching Map Local rule (`traffic_tools.py:100-115`).
pub fn map_local_response(
    map_local_rules: &[MapLocalRule],
    capture_paused: bool,
    ctx: &mut FlowRuleContext,
    req: &RuleRequest,
) -> Option<RuleResponse> {
    if ctx.bypass_rules(capture_paused) {
        return None;
    }
    let rule = first_map_local_rule(map_local_rules, ctx.match_url(&req.url), &req.method)?;
    let headers: Vec<(String, String)> = rule
        .headers
        .iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("content-length")
                && !k.eq_ignore_ascii_case("transfer-encoding")
        })
        .cloned()
        .collect();
    let body = if req.method.eq_ignore_ascii_case("HEAD") || matches!(rule.status_code, 204 | 304) {
        Vec::new()
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(&rule.body_base64)
            .unwrap_or_default()
    };
    ctx.map_local_id = Some(rule.id.clone());
    if let Some(delays) = &rule.event_delays_ms
        && !delays.is_empty()
    {
        ctx.fixture_delays = Some(delays.clone());
    }
    Some(RuleResponse {
        status_code: rule.status_code,
        headers,
        body: Some(body),
        is_streamed: false,
    })
}

/// Apply the first matching Map Remote rule (`traffic_rules.py:192-210`).
pub fn map_remote(
    map_remote_rules: &[MapRemoteRule],
    capture_paused: bool,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
) -> bool {
    if ctx.bypass_rules(capture_paused) {
        return false;
    }
    let Some(rule) = first_map_remote_rule(map_remote_rules, ctx.match_url(&req.url), &req.method)
    else {
        return false;
    };
    let original_url = req.url.clone();
    ctx.original_url = Some(original_url.clone());

    let Some(mut parts) = parse_url_parts(&req.url) else {
        return false;
    };
    let original_host_header = req.header("host").map(str::to_string);
    parts.path = remap_path(
        &parts.path,
        rule.path_from.as_deref(),
        rule.path_to.as_deref(),
    );
    parts.scheme = rule.scheme.to_ascii_lowercase();
    parts.host = rule
        .host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    parts.port = rule
        .port
        .filter(|&p| p > 0)
        .unwrap_or_else(|| default_port_for_scheme(&parts.scheme));
    req.url = format_url_parts(&parts);

    if rule.keep_host.unwrap_or(false) {
        if let Some(orig_host) = original_host_header {
            set_header_case_insensitive(&mut req.headers, "Host", orig_host);
        }
    } else if original_host_header.is_some() {
        let new_host_hdr = if parts.port == default_port_for_scheme(&parts.scheme) {
            if parts.host.contains(':') {
                format!("[{}]", parts.host)
            } else {
                parts.host.clone()
            }
        } else if parts.host.contains(':') {
            format!("[{}]:{}", parts.host, parts.port)
        } else {
            format!("{}:{}", parts.host, parts.port)
        };
        set_header_case_insensitive(&mut req.headers, "Host", new_host_hdr);
    }

    if let Some(ops) = &rule.header_ops {
        apply_header_ops(&mut req.headers, ops);
    }
    ctx.note_rule(
        "map-remote",
        &rule.id,
        &rule.name,
        Some(format!("{original_url} -> {}", req.url)),
    );
    true
}

/// Apply all matching request Rewrite rules in order (`traffic_rules.py:213-219`).
pub fn rewrite_request(
    rewrite_rules: &[RewriteRule],
    capture_paused: bool,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
) {
    if ctx.bypass_rules(capture_paused) {
        return;
    }
    let match_url = ctx.match_url(&req.url).to_string();
    for rule in rewrite_rules {
        if rule.phase == "request"
            && matches_pattern_method(
                rule.enabled,
                &rule.method,
                &rule.pattern,
                &req.method,
                &match_url,
            )
        {
            if let Some(ops) = &rule.header_ops {
                apply_header_ops(&mut req.headers, ops);
            }
            ctx.note_rule(
                "rewrite",
                &rule.id,
                &rule.name,
                Some("request headers".to_string()),
            );
        }
    }
}

fn matching_response_rewrites<'a>(
    rewrite_rules: &'a [RewriteRule],
    capture_paused: bool,
    ctx: &FlowRuleContext,
    req: &RuleRequest,
    resp: Option<&RuleResponse>,
) -> Vec<&'a RewriteRule> {
    if ctx.bypass_rules(capture_paused) || resp.is_none() || ctx.map_local_id.is_some() {
        return Vec::new();
    }
    let match_url = ctx.match_url(&req.url);
    rewrite_rules
        .iter()
        .filter(|rule| {
            rule.phase == "response"
                && matches_pattern_method(
                    rule.enabled,
                    &rule.method,
                    &rule.pattern,
                    &req.method,
                    match_url,
                )
        })
        .collect()
}

/// Apply response Rewrite headers & status idempotently (`traffic_rules.py:228-239`).
pub fn rewrite_response_headers(
    rewrite_rules: &[RewriteRule],
    capture_paused: bool,
    ctx: &mut FlowRuleContext,
    req: &RuleRequest,
    resp: Option<&mut RuleResponse>,
) {
    if ctx.rewrite_headers_done {
        return;
    }
    ctx.rewrite_headers_done = true;
    let Some(resp) = resp else {
        return;
    };
    let matches: Vec<RewriteRule> =
        matching_response_rewrites(rewrite_rules, capture_paused, ctx, req, Some(resp))
            .into_iter()
            .cloned()
            .collect();
    for rule in matches {
        let mut changed = false;
        if let Some(ops) = &rule.header_ops
            && !ops.is_empty()
        {
            apply_header_ops(&mut resp.headers, ops);
            changed = true;
        }
        if let Some(code) = rule.status_code
            && code != 0
        {
            resp.status_code = code;
            changed = true;
        }
        if changed {
            ctx.note_rule(
                "rewrite",
                &rule.id,
                &rule.name,
                Some("response headers/status".to_string()),
            );
        }
    }
}

fn reencode_body_if_needed(bytes: &[u8], content_encoding: &str) -> Option<Vec<u8>> {
    let enc = content_encoding.trim().to_ascii_lowercase();
    match enc.as_str() {
        "" | "identity" => Some(bytes.to_vec()),
        "gzip" => {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(bytes).ok()?;
            enc.finish().ok()
        }
        "deflate" => {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(bytes).ok()?;
            enc.finish().ok()
        }
        "deflateraw" => {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(bytes).ok()?;
            enc.finish().ok()
        }
        "br" => {
            let mut out = Vec::new();
            {
                let mut enc = BrotliCompressorWriter::new(&mut out, 4096, 4, 20);
                enc.write_all(bytes).ok()?;
            }
            Some(out)
        }
        "zstd" => zstd::stream::encode_all(bytes, 0).ok(),
        _ => None,
    }
}

/// Size of `text_len` bytes after replacing `count` non-overlapping matches of a `find_len`-byte
/// needle with `replace_len` bytes, saturating instead of overflowing.
fn rewritten_len(text_len: usize, find_len: usize, replace_len: usize, count: usize) -> usize {
    let removed = find_len.saturating_mul(count);
    let added = replace_len.saturating_mul(count);
    text_len.saturating_sub(removed).saturating_add(added)
}

/// Apply response Rewrite literal body find/replace on complete, buffered, UTF-8 non-SSE bodies
/// within `MAX_REWRITE_BODY` (8 MiB). A rewrite whose result would exceed `MAX_CAPTURE` (32 MiB)
/// is skipped with a note, and the original body is forwarded unchanged
/// within `MAX_REWRITE_BODY` (8 MiB) (`traffic_rules.py:242-277`).
pub fn rewrite_response_body(
    rewrite_rules: &[RewriteRule],
    capture_paused: bool,
    ctx: &mut FlowRuleContext,
    req: &RuleRequest,
    resp: Option<&mut RuleResponse>,
) {
    let Some(resp) = resp else {
        return;
    };
    let matches: Vec<RewriteRule> =
        matching_response_rewrites(rewrite_rules, capture_paused, ctx, req, Some(resp))
            .into_iter()
            .cloned()
            .collect();
    for rule in matches {
        let find = rule.body_find.as_deref().unwrap_or("");
        if find.is_empty() {
            continue;
        }
        let mut skipped: Option<&'static str> = None;
        let mut decoded_text: Option<String> = None;

        if resp.is_streamed || ctx.is_active_sse_stream || resp.body.is_none() {
            skipped = Some("streamed body not rewritten");
        } else if resp
            .header("content-type")
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
        {
            skipped = Some("SSE body not rewritten");
        } else if resp
            .body
            .as_ref()
            .is_some_and(|b| b.len() > MAX_REWRITE_BODY)
        {
            skipped = Some("body over 8 MiB not rewritten");
        } else if let Some(raw) = &resp.body {
            let encoding = resp.header("content-encoding").unwrap_or("");
            match decode_preview(raw, encoding, MAX_REWRITE_BODY) {
                Err(_) => {
                    skipped = Some("undecodable body not rewritten");
                }
                Ok(decoded) if decoded.len() > MAX_REWRITE_BODY => {
                    skipped = Some("decoded body over 8 MiB not rewritten");
                }
                Ok(decoded) => match String::from_utf8(decoded) {
                    Ok(s) => decoded_text = Some(s),
                    Err(_) => skipped = Some("non-UTF-8 body not rewritten"),
                },
            }
        }

        if let Some(reason) = skipped {
            ctx.note_rule("rewrite", &rule.id, &rule.name, Some(reason.to_string()));
            continue;
        }
        if let Some(text) = decoded_text {
            let count = text.matches(find).count();
            let replace = rule.body_replace.as_deref().unwrap_or("");
            if count > 0
                && rewritten_len(text.len(), find.len(), replace.len(), count) > MAX_CAPTURE
            {
                // Bound the result before allocating: a short find with a long replacement
                // could otherwise grow the body without limit. Forward the original unchanged.
                ctx.note_rule(
                    "rewrite",
                    &rule.id,
                    &rule.name,
                    Some("rewritten body over 32 MiB not rewritten".to_string()),
                );
                continue;
            }
            if count > 0 {
                let replaced = text.replace(find, replace);
                let encoding = resp.header("content-encoding").unwrap_or("").to_string();
                let new_wire = match reencode_body_if_needed(replaced.as_bytes(), &encoding) {
                    Some(encoded) => encoded,
                    None => {
                        remove_header_case_insensitive(&mut resp.headers, "content-encoding");
                        replaced.into_bytes()
                    }
                };
                set_header_case_insensitive(
                    &mut resp.headers,
                    "content-length",
                    new_wire.len().to_string(),
                );
                resp.body = Some(new_wire);
                let suffix = if count == 1 { "" } else { "s" };
                ctx.note_rule(
                    "rewrite",
                    &rule.id,
                    &rule.name,
                    Some(format!("body: {count} replacement{suffix}")),
                );
            }
        }
    }
}

/// Validate and apply an edited message object to a [`RuleRequest`] (`service.py:151-213`).
pub fn apply_message_to_request(req: &mut RuleRequest, value: &Value) -> Result<(), CoreError> {
    let Some(obj) = value.as_object() else {
        return Err(CoreError::Validation(
            "Edited message must be an object".to_string(),
        ));
    };
    let checked_headers = parse_checked_headers(obj, &req.headers)?;

    let method = match obj.get("method") {
        Some(v) => v
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| CoreError::Validation("Invalid method".to_string()))?,
        None => req.method.clone(),
    };
    if !is_http_token(&method) {
        return Err(CoreError::Validation("Invalid method".to_string()));
    }

    let url = match obj.get("url") {
        Some(v) => v.as_str().map(str::to_string).ok_or_else(|| {
            CoreError::Validation("URL must be an absolute HTTP(S) URL".to_string())
        })?,
        None => req.url.clone(),
    };
    validate_edited_url(&url, &req.url)?;

    let original = req.to_http_message();
    let mut new_headers = checked_headers;
    let body = resolve_edited_body(
        obj,
        &original,
        &req.body,
        req.is_streamed && req.body_unavailable,
        false,
        &mut new_headers,
    )?;

    req.headers = new_headers;
    req.url = url;
    req.method = method;
    if let Some(b) = body {
        set_header_case_insensitive(&mut req.headers, "content-length", b.len().to_string());
        req.body = b;
    }
    Ok(())
}

/// Validate and apply an edited message object to a [`RuleResponse`] (`service.py:151-213`).
pub fn apply_message_to_response(
    resp: &mut RuleResponse,
    value: &Value,
    headers_only: bool,
) -> Result<(), CoreError> {
    let Some(obj) = value.as_object() else {
        return Err(CoreError::Validation(
            "Edited message must be an object".to_string(),
        ));
    };
    let checked_headers = parse_checked_headers(obj, &resp.headers)?;

    let status = match obj.get("statusCode") {
        Some(v) => v
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| CoreError::Validation("Editable status must be 200..599".to_string()))?,
        None => resp.status_code,
    };
    if !(200..=599).contains(&status) && !(status == 101 && resp.status_code == 101) {
        return Err(CoreError::Validation(
            "Editable status must be 200..599".to_string(),
        ));
    }

    let original = resp.to_http_message();
    let raw_slice = resp.body.as_deref().unwrap_or(&[]);
    let mut new_headers = checked_headers;
    let body = resolve_edited_body(
        obj,
        &original,
        raw_slice,
        resp.body.is_none() && resp.is_streamed,
        headers_only,
        &mut new_headers,
    )?;

    resp.headers = new_headers;
    resp.status_code = status;
    if let Some(b) = body {
        if status == 101 {
            remove_header_case_insensitive(&mut resp.headers, "content-length");
        } else if matches!(status, 204 | 304) {
            resp.body = Some(Vec::new());
            remove_header_case_insensitive(&mut resp.headers, "content-length");
        } else {
            set_header_case_insensitive(&mut resp.headers, "content-length", b.len().to_string());
            resp.body = Some(b);
        }
    }
    Ok(())
}

fn parse_checked_headers(
    obj: &Map<String, Value>,
    fallback: &[(String, String)],
) -> Result<Vec<(String, String)>, CoreError> {
    let Some(val) = obj.get("headers") else {
        return Ok(fallback.to_vec());
    };
    let Some(arr) = val.as_array() else {
        return Err(CoreError::Validation(
            "headers must be an array of [name,value] pairs".to_string(),
        ));
    };
    if arr.len() > 1000 {
        return Err(CoreError::Validation(
            "headers must be an array of [name,value] pairs".to_string(),
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    for pair in arr {
        let Some(pair_arr) = pair.as_array() else {
            return Err(CoreError::Validation("Invalid header pair".to_string()));
        };
        if pair_arr.len() != 2 {
            return Err(CoreError::Validation("Invalid header pair".to_string()));
        }
        let name = pair_arr[0]
            .as_str()
            .ok_or_else(|| CoreError::Validation("Invalid HTTP header".to_string()))?;
        let val_str = pair_arr[1]
            .as_str()
            .ok_or_else(|| CoreError::Validation("Invalid HTTP header".to_string()))?;
        if !is_http_token(name)
            || val_str.contains('\r')
            || val_str.contains('\n')
            || val_str.contains('\0')
            || !val_str.chars().all(|c| (c as u32) <= 0xff)
        {
            return Err(CoreError::Validation("Invalid HTTP header".to_string()));
        }
        out.push((name.to_string(), val_str.to_string()));
    }
    Ok(out)
}

fn validate_edited_url(url: &str, original_url: &str) -> Result<(), CoreError> {
    if url.contains('\r') || url.contains('\n') || url.contains('\0') {
        return Err(CoreError::Validation(
            "URL must be an absolute HTTP(S) URL".to_string(),
        ));
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return Err(CoreError::Validation(
            "URL must be an absolute HTTP(S) URL".to_string(),
        ));
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(CoreError::Validation(
            "URL must be an absolute HTTP(S) URL".to_string(),
        ));
    }
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_only = netloc.rsplit('@').next().unwrap_or(netloc);
    if host_only.is_empty() {
        return Err(CoreError::Validation(
            "URL must be an absolute HTTP(S) URL".to_string(),
        ));
    }
    if url != original_url
        && (url.contains('\\')
            || netloc.contains('@')
            || url.bytes().any(|b| b <= 0x20 || b == 0x7f))
    {
        return Err(CoreError::Validation(
            "Edited URL cannot contain user information, backslashes, whitespace or control characters"
                .to_string(),
        ));
    }
    Ok(())
}

fn resolve_edited_body(
    obj: &Map<String, Value>,
    original: &HttpMessage,
    raw_bytes: &[u8],
    streamed_unavailable: bool,
    mut headers_only: bool,
    headers: &mut Vec<(String, String)>,
) -> Result<Option<Vec<u8>>, CoreError> {
    if streamed_unavailable {
        let has_body_edit = obj
            .get("body")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || obj
                .get("bodyBase64")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
        if has_body_edit {
            return Err(CoreError::Validation(
                "Streamed body is unavailable for editing".to_string(),
            ));
        }
        headers_only = true;
    }
    if headers_only {
        return Ok(None);
    }

    let body_field = obj
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or(&original.body);
    let b64_field = obj
        .get("bodyBase64")
        .and_then(Value::as_str)
        .unwrap_or(&original.body_base64);

    if original.body_unavailable.unwrap_or(false)
        && (body_field != original.body || b64_field != original.body_base64)
    {
        return Err(CoreError::Validation(
            "Body exceeds the inspection limit; only headers and status can be edited".to_string(),
        ));
    }

    let body = if body_field != original.body {
        remove_header_case_insensitive(headers, "content-encoding");
        body_field.as_bytes().to_vec()
    } else if b64_field != original.body_base64 {
        base64::engine::general_purpose::STANDARD
            .decode(b64_field)
            .map_err(|_| CoreError::Validation("Invalid bodyBase64".to_string()))?
    } else {
        raw_bytes.to_vec()
    };

    if body.len() > MAX_BODY {
        return Err(CoreError::Validation(
            "Edited body exceeds 8 MiB".to_string(),
        ));
    }
    remove_header_case_insensitive(headers, "transfer-encoding");
    Ok(Some(body))
}

/// Restore original request and clear unsent Map Local response on pause (`service.py:616-620, 1266-1275`).
pub fn restore_flow_on_pause(
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    resp: &mut Option<RuleResponse>,
) {
    ctx.passthrough = true;
    if ctx.map_local_id.take().is_some() {
        *resp = None;
        if let Some(orig) = ctx.original_request.take() {
            *req = orig;
        }
    }
}

/// Run user scripts and optional breakpoint gate for `stage` (`service.py:627-695`).
/// Checks `capture_paused` / `epoch` before & after every script and gate, discarding late edits.
pub fn process_user_rules(
    rules: &[Rule],
    is_paused_and_epoch: &dyn Fn() -> (bool, u64),
    ctx: &mut FlowRuleContext,
    stage: &str,
    req: &RuleRequest,
    resp: Option<&RuleResponse>,
    value: Value,
    script_executor: Option<&dyn ScriptExecutor>,
    gate_handler: Option<&dyn RuleGateHandler>,
) -> Result<Value, CoreError> {
    let (paused, start_epoch) = is_paused_and_epoch();
    if ctx.bypass_rules(paused) {
        return Ok(value);
    }
    let matches: Vec<Rule> = matching_user_rules(rules, paused, ctx, stage, &req.method, &req.url)
        .into_iter()
        .cloned()
        .collect();
    if matches.is_empty() {
        return Ok(value);
    }

    let original = value.clone();
    let mut current = value;

    for rule in &matches {
        let (now_paused, now_epoch) = is_paused_and_epoch();
        if ctx.bypass_rules(now_paused) || now_epoch != start_epoch {
            return Ok(original);
        }
        if let Some(script) = rule.script.as_deref()
            && !script.is_empty()
        {
            let Some(executor) = script_executor else {
                return Err(CoreError::Validation(
                    "JavaScript worker is unavailable".to_string(),
                ));
            };
            let hook = match stage {
                "request" => "onRequest",
                "response" => "onResponse",
                "event" => "onEvent",
                _ => "onRequest",
            };
            let req_val = serde_json::to_value(req.to_http_message())?;
            let resp_val = match resp {
                Some(r) => Some(serde_json::to_value(r.to_http_message())?),
                None => None,
            };
            let res = executor.execute(ScriptExecutionRequest {
                source: script.to_string(),
                hook: hook.to_string(),
                flow_id: ctx.flow_id.clone(),
                url: req.url.clone(),
                request: req_val,
                response: resp_val,
                stage_key: stage.to_string(),
                stage_value: current.clone(),
            })?;
            let (after_paused, after_epoch) = is_paused_and_epoch();
            if ctx.bypass_rules(after_paused) || after_epoch != start_epoch {
                return Ok(original);
            }
            if !res.value.is_object() {
                return Err(CoreError::Validation(
                    "JavaScript hooks must return an object".to_string(),
                ));
            }
            ctx.append_logs(&res.logs);
            current = res.value;
        }
    }

    let (before_gate_paused, before_gate_epoch) = is_paused_and_epoch();
    if ctx.bypass_rules(before_gate_paused) || before_gate_epoch != start_epoch {
        return Ok(original);
    }

    if matches.iter().any(|r| r.breakpoint.unwrap_or(false))
        && let Some(handler) = gate_handler
    {
        let matched_ids: Vec<String> = matches.iter().map(|r| r.id.clone()).collect();
        let gated = handler.pause_at_gate(
            ctx,
            stage,
            &req.url,
            &req.method,
            &matched_ids,
            current,
            original.clone(),
        )?;
        let (after_gate_paused, after_gate_epoch) = is_paused_and_epoch();
        if ctx.bypass_rules(after_gate_paused) || after_gate_epoch != start_epoch {
            return Ok(original);
        }
        current = gated;
    }

    Ok(current)
}

/// Configuration snapshot passed to [`execute_request_stage`].
pub struct RequestStageInput<'a> {
    pub rules: &'a [Rule],
    pub block_rules: &'a [BlockRule],
    pub map_local_rules: &'a [MapLocalRule],
    pub map_remote_rules: &'a [MapRemoteRule],
    pub rewrite_rules: &'a [RewriteRule],
    pub scenarios: &'a [ScenarioConfig],
}

/// Execute the full request stage in exact Python precedence (`service.py:1011-1051`):
/// user `rules` (scripts -> breakpoint gate) -> Block -> Map Local -> Map Remote ->
/// request Rewrite -> scenario `http-error-once`.
pub fn execute_request_stage(
    cfg: &RequestStageInput<'_>,
    scenario_used: &mut HashSet<String>,
    is_paused_and_epoch: &dyn Fn() -> (bool, u64),
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    resp: &mut Option<RuleResponse>,
    script_executor: Option<&dyn ScriptExecutor>,
    gate_handler: Option<&dyn RuleGateHandler>,
) -> Result<RequestStageOutcome, CoreError> {
    let (paused, start_epoch) = is_paused_and_epoch();
    if ctx.bypass_rules(paused) {
        ctx.passthrough = true;
        return Ok(RequestStageOutcome::Passthrough);
    }

    let has_original_backup = cfg.map_local_rules.iter().any(|r| r.enabled)
        || cfg.scenarios.iter().any(|s| s.enabled)
        || !cfg.map_remote_rules.is_empty()
        || !cfg.rewrite_rules.is_empty()
        || !cfg.block_rules.is_empty();
    let original_req_snapshot = if has_original_backup {
        Some(req.clone())
    } else {
        None
    };

    // The message build, JSON round trip and compare are only needed when a user rule can edit
    // the request; otherwise they cost O(body) for nothing.
    let user_edit = if user_rules_match(cfg.rules, paused, ctx, "request", &req.method, &req.url) {
        let original_msg = serde_json::to_value(req.to_http_message())?;
        let edited_val = process_user_rules(
            cfg.rules,
            is_paused_and_epoch,
            ctx,
            "request",
            req,
            None,
            original_msg.clone(),
            script_executor,
            gate_handler,
        )?;
        Some((original_msg, edited_val))
    } else {
        None
    };
    let (paused_now, current_epoch) = is_paused_and_epoch();
    if paused_now || current_epoch != start_epoch {
        ctx.passthrough = true;
        return Ok(RequestStageOutcome::Passthrough);
    }
    if let Some((original_msg, edited_val)) = user_edit
        && edited_val != original_msg
    {
        apply_message_to_request(req, &edited_val)?;
    }

    if let Some(block_res) = block_request(cfg.block_rules, paused_now, ctx, req) {
        match block_res {
            Err(reason) => return Ok(RequestStageOutcome::CloseConnection(reason)),
            Ok(synthetic) => {
                *resp = Some(synthetic);
                ctx.original_request = original_req_snapshot;
                return Ok(RequestStageOutcome::SyntheticResponse);
            }
        }
    }

    if let Some(local_resp) = map_local_response(cfg.map_local_rules, paused_now, ctx, req) {
        *resp = Some(local_resp);
        ctx.original_request = original_req_snapshot;
        return Ok(RequestStageOutcome::SyntheticResponse);
    }

    map_remote(cfg.map_remote_rules, paused_now, ctx, req);
    rewrite_request(cfg.rewrite_rules, paused_now, ctx, req);
    let (matched_scenario, scenario_err) = scenarios::on_request(
        cfg.scenarios,
        scenario_used,
        ctx.bypass_rules(paused_now),
        &req.method,
        &req.url,
    );
    if matched_scenario.is_some() {
        ctx.scenario = matched_scenario;
    }
    if let Some(err_resp) = scenario_err {
        ctx.map_local_id = Some(err_resp.rule_id);
        *resp = Some(RuleResponse {
            status_code: err_resp.status_code,
            headers: err_resp.headers,
            body: Some(err_resp.body),
            is_streamed: false,
        });
        ctx.original_request = original_req_snapshot;
        return Ok(RequestStageOutcome::SyntheticResponse);
    }

    Ok(RequestStageOutcome::ForwardUpstream)
}

/// Execute the `responseheaders` stage (`service.py:1053-1097`).
pub fn execute_response_headers_stage(
    rewrite_rules: &[RewriteRule],
    is_paused: bool,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    resp: &mut Option<RuleResponse>,
) {
    rewrite_response_headers(rewrite_rules, is_paused, ctx, req, resp.as_mut());
    if ctx.bypass_rules(is_paused) {
        ctx.response_processed = true;
        if ctx.map_local_id.take().is_some() {
            *resp = None;
            if let Some(orig) = ctx.original_request.take() {
                *req = orig;
            }
        }
    }
}

/// Execute the `response` stage (`service.py:1262-1324`).
/// Runs response Rewrite headers & body first, then user `rules` scripts and breakpoint gate.
pub fn execute_response_stage(
    rules: &[Rule],
    rewrite_rules: &[RewriteRule],
    is_paused_and_epoch: &dyn Fn() -> (bool, u64),
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    resp: &mut Option<RuleResponse>,
    script_executor: Option<&dyn ScriptExecutor>,
    gate_handler: Option<&dyn RuleGateHandler>,
) -> Result<(), CoreError> {
    let (paused, _) = is_paused_and_epoch();
    if ctx.bypass_rules(paused) {
        restore_flow_on_pause(ctx, req, resp);
        return Ok(());
    }

    rewrite_response_headers(rewrite_rules, paused, ctx, req, resp.as_mut());
    rewrite_response_body(rewrite_rules, paused, ctx, req, resp.as_mut());

    if !ctx.is_active_sse_stream
        && !ctx.response_processed
        && user_rules_match(rules, paused, ctx, "response", &req.method, &req.url)
    {
        if let Some(r) = resp.as_mut() {
            let original_msg = serde_json::to_value(r.to_http_message())?;
            let edited_val = process_user_rules(
                rules,
                is_paused_and_epoch,
                ctx,
                "response",
                req,
                Some(r),
                original_msg.clone(),
                script_executor,
                gate_handler,
            )?;
            if edited_val != original_msg {
                let headers_only = req.method.eq_ignore_ascii_case("HEAD");
                apply_message_to_response(r, &edited_val, headers_only)?;
            }
        }
    }

    let (paused_after, _) = is_paused_and_epoch();
    if ctx.bypass_rules(paused_after) && ctx.map_local_id.is_some() {
        restore_flow_on_pause(ctx, req, resp);
    }
    Ok(())
}

/// Execute the `event` stage (`service.py:1221-1233`): scenario `on_event`, then user `rules`.
pub fn execute_event_stage(
    rules: &[Rule],
    is_paused_and_epoch: &dyn Fn() -> (bool, u64),
    ctx: &mut FlowRuleContext,
    req: &RuleRequest,
    resp: Option<&RuleResponse>,
    event: &mut SseEvent,
    script_executor: Option<&dyn ScriptExecutor>,
    gate_handler: Option<&dyn RuleGateHandler>,
) -> Result<ScenarioEventDecision, CoreError> {
    let (paused, _) = is_paused_and_epoch();
    let decision = scenarios::on_event(
        ctx.scenario.as_ref(),
        ctx.bypass_rules(paused),
        ctx.map_local_id.as_deref(),
        event.event.as_deref(),
        event.sequence,
    );
    if decision.disconnect_after {
        ctx.disconnect_after_send = true;
    }

    let original_val = serde_json::to_value(&*event)?;
    let edited_val = process_user_rules(
        rules,
        is_paused_and_epoch,
        ctx,
        "event",
        req,
        resp,
        original_val.clone(),
        script_executor,
        gate_handler,
    )?;
    if edited_val != original_val {
        let updated: SseEvent = serde_json::from_value(edited_val)?;
        *event = updated;
    }
    Ok(decision)
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::models::ScriptExecutionResult;

    fn req(url: &str, method: &str) -> RuleRequest {
        RuleRequest {
            url: url.to_string(),
            method: method.to_string(),
            headers: vec![("Host".to_string(), "api.example.com".to_string())],
            body: Vec::new(),
            is_streamed: false,
            body_unavailable: false,
        }
    }

    fn block_rule(id: &str, action: &str, status: u16) -> BlockRule {
        BlockRule {
            id: id.to_string(),
            name: id.to_uppercase(),
            enabled: true,
            method: "*".to_string(),
            pattern: "https://api.example.com/*".to_string(),
            group: None,
            action: action.to_string(),
            status_code: status,
            body: Some("Blocked by policy".to_string()),
        }
    }

    fn map_local_rule(id: &str) -> MapLocalRule {
        MapLocalRule {
            id: id.to_string(),
            name: "Local".to_string(),
            enabled: true,
            method: "*".to_string(),
            pattern: "*".to_string(),
            status_code: 200,
            headers: vec![("content-length".to_string(), "999".to_string())],
            body_base64: base64::engine::general_purpose::STANDARD.encode(b"local"),
            file_name: None,
            event_delays_ms: None,
        }
    }

    fn map_remote_rule(id: &str) -> MapRemoteRule {
        MapRemoteRule {
            id: id.to_string(),
            name: "Remote".to_string(),
            enabled: true,
            method: "*".to_string(),
            pattern: "https://api.example.com/*".to_string(),
            group: None,
            scheme: "https".to_string(),
            host: "staging.example.com".to_string(),
            port: None,
            path_from: Some("/v1".to_string()),
            path_to: Some("/staging/v2".to_string()),
            keep_host: Some(false),
            header_ops: Some(vec![
                HeaderOp {
                    op: "set".to_string(),
                    name: "Authorization".to_string(),
                    value: Some("Bearer staging".to_string()),
                },
                HeaderOp {
                    op: "remove".to_string(),
                    name: "Cookie".to_string(),
                    value: None,
                },
            ]),
        }
    }

    #[test]
    fn request_precedence_user_rules_then_block_then_map_local_then_remote_and_rewrite() {
        let trace = Mutex::new(Vec::<&'static str>::new());
        struct TraceScript<'a>(&'a Mutex<Vec<&'static str>>);
        impl ScriptExecutor for TraceScript<'_> {
            fn execute(
                &self,
                req: ScriptExecutionRequest,
            ) -> Result<ScriptExecutionResult, CoreError> {
                self.0.lock().unwrap().push("script");
                let mut val = req.stage_value;
                if let Some(arr) = val["headers"].as_array_mut() {
                    arr.push(serde_json::json!(["X-Script", "ran"]));
                }
                Ok(ScriptExecutionResult {
                    value: val,
                    logs: vec![serde_json::json!("script-log")],
                })
            }
        }
        struct TraceGate<'a>(&'a Mutex<Vec<&'static str>>);
        impl RuleGateHandler for TraceGate<'_> {
            fn pause_at_gate(
                &self,
                _ctx: &FlowRuleContext,
                _stage: &str,
                _url: &str,
                _method: &str,
                _matched_rules: &[String],
                value: Value,
                _original: Value,
            ) -> Result<Value, CoreError> {
                self.0.lock().unwrap().push("gate");
                Ok(value)
            }
        }

        let user_rule = Rule {
            id: "u1".to_string(),
            pattern: "*".to_string(),
            method: "*".to_string(),
            stages: vec!["request".to_string()],
            script: Some("/* script */".to_string()),
            breakpoint: Some(true),
            enabled: Some(true),
            order: None,
            folder_id: None,
            extra: Default::default(),
        };

        // Block precedes Map Local and Map Remote, AFTER user rules ran
        let cfg = RequestStageInput {
            rules: &[user_rule.clone()],
            block_rules: &[block_rule("b1", "respond", 451)],
            map_local_rules: &[map_local_rule("l1")],
            map_remote_rules: &[map_remote_rule("r1")],
            rewrite_rules: &[RewriteRule {
                id: "rw1".to_string(),
                name: "ReqRW".to_string(),
                enabled: true,
                method: "*".to_string(),
                pattern: "*".to_string(),
                group: None,
                phase: "request".to_string(),
                header_ops: Some(vec![HeaderOp {
                    op: "set".to_string(),
                    name: "X-Env".to_string(),
                    value: Some("qa".to_string()),
                }]),
                status_code: None,
                body_find: None,
                body_replace: None,
            }],
            scenarios: &[],
        };
        let mut used = HashSet::new();
        let mut ctx = FlowRuleContext::new("f1", "127.0.0.1");
        let mut r = req("https://api.example.com/v1/users?page=2", "GET");
        let mut resp = None;
        let outcome = execute_request_stage(
            &cfg,
            &mut used,
            &|| (false, 0),
            &mut ctx,
            &mut r,
            &mut resp,
            Some(&TraceScript(&trace)),
            Some(&TraceGate(&trace)),
        )
        .unwrap();
        assert_eq!(outcome, RequestStageOutcome::SyntheticResponse);
        assert_eq!(*trace.lock().unwrap(), vec!["script", "gate"]);
        assert_eq!(r.header("x-script"), Some("ran"));
        assert_eq!(resp.as_ref().unwrap().status_code, 451);
        assert_eq!(ctx.applied_rules[0].rule_type, "block");
        assert_eq!(r.host(), "api.example.com");

        // Without Block, Map Local precedes Map Remote & request Rewrite
        let cfg_local = RequestStageInput {
            rules: &[],
            block_rules: &[],
            ..cfg
        };
        let mut ctx2 = FlowRuleContext::new("f2", "127.0.0.1");
        let mut r2 = req("https://api.example.com/v1/users?page=2", "GET");
        let mut resp2 = None;
        let out2 = execute_request_stage(
            &cfg_local,
            &mut used,
            &|| (false, 0),
            &mut ctx2,
            &mut r2,
            &mut resp2,
            None,
            None,
        )
        .unwrap();
        assert_eq!(out2, RequestStageOutcome::SyntheticResponse);
        assert_eq!(resp2.unwrap().body.unwrap(), b"local");
        assert!(r2.header("x-env").is_none());

        // Without Block or Map Local, Map Remote + request Rewrite both apply & respect segment boundary
        let cfg_remote = RequestStageInput {
            rules: &[],
            block_rules: &[],
            map_local_rules: &[],
            ..cfg
        };
        let mut ctx3 = FlowRuleContext::new("f3", "127.0.0.1");
        let mut r3 = req("https://api.example.com/v1/users?page=2", "GET");
        r3.headers.push(("Cookie".to_string(), "s=1".to_string()));
        let mut resp3 = None;
        let out3 = execute_request_stage(
            &cfg_remote,
            &mut used,
            &|| (false, 0),
            &mut ctx3,
            &mut r3,
            &mut resp3,
            None,
            None,
        )
        .unwrap();
        assert_eq!(out3, RequestStageOutcome::ForwardUpstream);
        assert_eq!(
            r3.url,
            "https://staging.example.com/staging/v2/users?page=2"
        );
        assert_eq!(r3.header("host"), Some("staging.example.com"));
        assert_eq!(r3.header("x-env"), Some("qa"));
        assert!(r3.header("cookie").is_none());
        assert_eq!(
            ctx3.applied_rules
                .iter()
                .map(|a| a.rule_type.as_str())
                .collect::<Vec<_>>(),
            vec!["map-remote", "rewrite"]
        );

        // Segment boundary: /v1 does not match /v10
        assert_eq!(
            remap_path("/v10/users", Some("/v1"), Some("/staging")),
            "/v10/users"
        );
    }

    #[test]
    fn response_rewrite_skips_results_over_capture_limit() {
        assert_eq!(rewritten_len(10, 1, 3, 2), 14);
        assert_eq!(rewritten_len(10, 3, 1, 2), 6);
        assert_eq!(rewritten_len(1, 1, usize::MAX, 2), usize::MAX);

        // 64 KiB of `a`, each replaced by 1 KiB: 64 MiB result, over the 32 MiB limit.
        let body = vec![b'a'; 64 * 1024];
        let rw = RewriteRule {
            id: "grow".to_string(),
            name: "Grow".to_string(),
            enabled: true,
            method: "*".to_string(),
            pattern: "*".to_string(),
            group: None,
            phase: "response".to_string(),
            header_ops: None,
            status_code: None,
            body_find: Some("a".to_string()),
            body_replace: Some("x".repeat(1024)),
        };
        let r = req("https://api.example.com/x", "GET");
        let mut ctx = FlowRuleContext::new("grow", "127.0.0.1");
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![
                ("content-type".to_string(), "text/plain".to_string()),
                ("content-length".to_string(), body.len().to_string()),
            ],
            body: Some(body.clone()),
            is_streamed: false,
        });
        rewrite_response_body(
            std::slice::from_ref(&rw),
            false,
            &mut ctx,
            &r,
            resp.as_mut(),
        );
        let resp = resp.unwrap();
        assert_eq!(resp.body.as_deref(), Some(body.as_slice()));
        assert_eq!(resp.header("content-length"), Some("65536"));
        assert_eq!(
            ctx.applied_rules[0].detail.as_deref(),
            Some("rewritten body over 32 MiB not rewritten")
        );

        // The same rule within the limit still applies.
        let mut ctx_ok = FlowRuleContext::new("ok", "127.0.0.1");
        let mut small = Some(RuleResponse {
            status_code: 200,
            headers: vec![("content-type".to_string(), "text/plain".to_string())],
            body: Some(b"aa".to_vec()),
            is_streamed: false,
        });
        rewrite_response_body(&[rw], false, &mut ctx_ok, &r, small.as_mut());
        assert_eq!(small.unwrap().body.unwrap().len(), 2048);
    }

    #[test]
    fn response_rewrite_skips_sse_streamed_binary_oversized_and_bounds_compressed() {
        let rw = RewriteRule {
            id: "rw".to_string(),
            name: "BodyRW".to_string(),
            enabled: true,
            method: "*".to_string(),
            pattern: "*".to_string(),
            group: None,
            phase: "response".to_string(),
            header_ops: None,
            status_code: Some(503),
            body_find: Some("a".to_string()),
            body_replace: Some("b".to_string()),
        };
        let r = req("https://api.example.com/x", "GET");

        // SSE skipped
        let mut ctx = FlowRuleContext::new("s1", "127.0.0.1");
        let mut sse_resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
            body: Some(b"data: a\n\n".to_vec()),
            is_streamed: false,
        });
        rewrite_response_body(&[rw.clone()], false, &mut ctx, &r, sse_resp.as_mut());
        assert_eq!(sse_resp.unwrap().body.unwrap(), b"data: a\n\n");
        assert!(
            ctx.applied_rules[0]
                .detail
                .as_deref()
                .unwrap()
                .contains("not rewritten")
        );

        // Compressed body decoded & replaced
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"aaa").unwrap();
        let compressed = gz.finish().unwrap();
        let mut ctx2 = FlowRuleContext::new("s2", "127.0.0.1");
        let mut gz_resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![
                ("content-type".to_string(), "text/plain".to_string()),
                ("content-encoding".to_string(), "gzip".to_string()),
            ],
            body: Some(compressed),
            is_streamed: false,
        });
        rewrite_response_headers(&[rw.clone()], false, &mut ctx2, &r, gz_resp.as_mut());
        rewrite_response_body(&[rw.clone()], false, &mut ctx2, &r, gz_resp.as_mut());
        let final_resp = gz_resp.unwrap();
        assert_eq!(final_resp.status_code, 503);
        let decoded = decode_preview(final_resp.body.as_deref().unwrap(), "gzip", 1024).unwrap();
        assert_eq!(decoded, b"bbb");

        // Decompression bomb > 8 MiB kept untouched
        let mut bomb_enc = GzEncoder::new(Vec::new(), Compression::default());
        bomb_enc
            .write_all(&vec![b'a'; MAX_REWRITE_BODY + 1024])
            .unwrap();
        let bomb = bomb_enc.finish().unwrap();
        assert!(bomb.len() < MAX_REWRITE_BODY);
        let mut ctx3 = FlowRuleContext::new("s3", "127.0.0.1");
        let mut bomb_resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![
                ("content-type".to_string(), "text/plain".to_string()),
                ("content-encoding".to_string(), "gzip".to_string()),
            ],
            body: Some(bomb.clone()),
            is_streamed: false,
        });
        rewrite_response_body(&[rw], false, &mut ctx3, &r, bomb_resp.as_mut());
        assert_eq!(bomb_resp.unwrap().body.unwrap(), bomb);
        assert_eq!(
            ctx3.applied_rules[0].detail.as_deref(),
            Some("decoded body over 8 MiB not rewritten")
        );
    }

    #[test]
    fn pause_restores_originals_and_oversized_upload_matching_block_rejected() {
        let br = block_rule("b1", "respond", 403);
        let mut ctx = FlowRuleContext::new("u1", "127.0.0.1");
        let huge_headers = vec![("content-length".to_string(), (MAX_BODY + 1).to_string())];
        let err = check_request_upload_limit(
            &[],
            &[br],
            false,
            &ctx,
            "POST",
            "https://api.example.com/upload",
            &huge_headers,
        );
        assert_eq!(err.unwrap().0, 413);

        // Non-matching upload allowed
        assert!(
            check_request_upload_limit(
                &[],
                &[block_rule("b1", "respond", 403)],
                false,
                &ctx,
                "POST",
                "https://other.example.com/upload",
                &huge_headers,
            )
            .is_none()
        );

        // Pause restores original request and clears Map Local response
        let mut r = req("https://api.example.com/v1", "GET");
        let orig_r = r.clone();
        ctx.original_request = Some(orig_r.clone());
        ctx.map_local_id = Some("l1".to_string());
        r.url = "https://mutated.example.com/".to_string();
        let mut resp = Some(RuleResponse {
            status_code: 200,
            headers: vec![],
            body: Some(b"local".to_vec()),
            is_streamed: false,
        });
        restore_flow_on_pause(&mut ctx, &mut r, &mut resp);
        assert!(ctx.passthrough);
        assert!(resp.is_none());
        assert_eq!(r.url, orig_r.url);
    }

    #[test]
    fn unchanged_response_gate_preserves_content_length_in_place_and_reports_no_changes() {
        let orig = RuleResponse {
            status_code: 200,
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Content-Length".to_string(), "11".to_string()),
                ("X-Custom".to_string(), "keep".to_string()),
            ],
            body: Some(br#"{"ok":true}"#.to_vec()),
            is_streamed: false,
        };
        let candidate = serde_json::to_value(orig.to_http_message()).unwrap();
        let mut edited = orig.clone();
        apply_message_to_response(&mut edited, &candidate, false).unwrap();

        assert_eq!(edited.headers, orig.headers);
        let approval = crate::security::response_gate_approval(
            "gate-token",
            &candidate,
            orig.status_code,
            &orig.headers,
            orig.body.as_deref(),
            edited.status_code,
            &edited.headers,
            edited.body.as_deref(),
        )
        .unwrap();
        assert!(approval.is_none());

        let changes = crate::security::response_changes(
            orig.status_code,
            &orig.headers,
            orig.body.as_deref(),
            edited.status_code,
            &edited.headers,
            edited.body.as_deref(),
        );
        assert_eq!(changes["status"], serde_json::json!([200, 200]));
        assert_eq!(changes["headers"], serde_json::json!([]));
        assert_eq!(changes["omittedHeaders"], serde_json::json!(0));
        assert_eq!(changes["body"], serde_json::json!("unchanged"));
    }

    fn observer_rule(stage: &str, pattern: &str) -> Rule {
        Rule {
            id: format!("observe-{stage}"),
            pattern: pattern.to_string(),
            method: "*".to_string(),
            stages: vec![stage.to_string()],
            script: None,
            breakpoint: Some(false),
            enabled: Some(true),
            order: None,
            folder_id: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn user_rules_match_agrees_with_matching_user_rules() {
        let mut disabled = observer_rule("request", "https://api.example.com/*");
        disabled.enabled = Some(false);
        let rules = vec![
            disabled,
            observer_rule("response", "https://api.example.com/*"),
            observer_rule("request", "https://other.example.com/*"),
        ];
        let mut passthrough = FlowRuleContext::new("flow", "127.0.0.1");
        passthrough.passthrough = true;
        let ctx = FlowRuleContext::new("flow", "127.0.0.1");

        for (stage, url, paused, flow) in [
            ("request", "https://api.example.com/a", false, &ctx),
            ("response", "https://api.example.com/a", false, &ctx),
            ("response", "https://api.example.com/a", true, &ctx),
            ("response", "https://api.example.com/a", false, &passthrough),
            ("request", "https://other.example.com/a", false, &ctx),
            ("event", "https://api.example.com/a", false, &ctx),
        ] {
            assert_eq!(
                user_rules_match(&rules, paused, flow, stage, "GET", url),
                !matching_user_rules(&rules, paused, flow, stage, "GET", url).is_empty(),
                "{stage} {url} paused={paused}"
            );
        }
        assert!(!user_rules_match(
            &[],
            false,
            &ctx,
            "request",
            "GET",
            "https://a/"
        ));
    }

    #[test]
    fn stages_without_a_matching_user_rule_leave_the_flow_untouched() {
        let rules = vec![observer_rule("request", "https://other.example.com/*")];
        let cfg = RequestStageInput {
            rules: &rules,
            block_rules: &[],
            map_local_rules: &[],
            map_remote_rules: &[],
            rewrite_rules: &[],
            scenarios: &[],
        };
        let mut ctx = FlowRuleContext::new("flow", "127.0.0.1");
        let mut request = req("https://api.example.com/v1/items", "POST");
        request.body = b"payload".to_vec();
        let before = request.clone();
        let mut synthetic = None;
        let mut used = HashSet::new();

        let outcome = execute_request_stage(
            &cfg,
            &mut used,
            &|| (false, 0),
            &mut ctx,
            &mut request,
            &mut synthetic,
            None,
            None,
        )
        .unwrap();
        assert_eq!(outcome, RequestStageOutcome::ForwardUpstream);
        assert_eq!(request, before);
        assert!(synthetic.is_none());
        assert!(ctx.applied_rules.is_empty());

        let mut response = Some(RuleResponse {
            status_code: 200,
            headers: vec![("content-type".to_string(), "text/plain".to_string())],
            body: Some(b"body".to_vec()),
            is_streamed: false,
        });
        let before_response = response.clone();
        execute_response_stage(
            &rules,
            &[],
            &|| (false, 0),
            &mut ctx,
            &mut request,
            &mut response,
            None,
            None,
        )
        .unwrap();
        assert_eq!(response, before_response);
    }

    #[test]
    fn matching_user_rule_without_script_or_gate_still_round_trips_the_message() {
        let rules = vec![observer_rule("request", "https://api.example.com/*")];
        let cfg = RequestStageInput {
            rules: &rules,
            block_rules: &[],
            map_local_rules: &[],
            map_remote_rules: &[],
            rewrite_rules: &[],
            scenarios: &[],
        };
        let mut ctx = FlowRuleContext::new("flow", "127.0.0.1");
        let mut request = req("https://api.example.com/v1/items", "POST");
        request.body = b"payload".to_vec();
        let before = request.clone();
        let mut synthetic = None;
        let mut used = HashSet::new();
        let outcome = execute_request_stage(
            &cfg,
            &mut used,
            &|| (false, 0),
            &mut ctx,
            &mut request,
            &mut synthetic,
            None,
            None,
        )
        .unwrap();
        assert_eq!(outcome, RequestStageOutcome::ForwardUpstream);
        assert_eq!(request, before);
    }
}
