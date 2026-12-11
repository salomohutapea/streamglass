//! `AppStore`: the authoritative reactive UI store shared by every Streamglass window.
//!
//! The store is plain Rust (no GPUI types in its logic) so filtering, sorting, selection and
//! the domain tree are unit-testable without a window. GPUI owns it as an `Entity<AppStore>`
//! registered in the [`GlobalAppStore`] global; views `observe` it and react to [`StoreEvent`]s.
//!
//! Ported pure helpers (reference tree `frontend/src`):
//! - `traffic-preferences.mjs` (`isSSE`, `matchesLibrary`, `recordContentTypes`, `matchesQuickFilters`)
//! - `TrafficTable.tsx` (`columnValue`, `sortRecords`, `sslState`, `statusClass`, `requestTime`)
//! - `table-selection.mjs` + `App.tsx:424,453-466` (ID-based selection)
//! - `domain-tree.mjs`, `applications.mjs`, `device-labels.mjs`, `App.tsx:365-369` (filter pipeline)

use std::borrow::Borrow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{AnyWindowHandle, Entity, EventEmitter, Global};
use streamglass_core::{
    CaptureRecord, LanPendingRequest, PendingGate, RuleImportSummary, StateRow,
};
use streamglass_platform::device_control::{DeviceApp, DeviceCatalog, DeviceMedia, DeviceSummary};
use streamglass_platform::device_setup::DeviceInventory;
use streamglass_platform::updater::UpdateInfo;

use crate::bridge::{
    ApprovalRequest, EngineSnapshot, McpStatus, RuleKind, Toast, UiEvent, UtilityWindowRoute,
};
use crate::editors::RuleImportNotice;
use crate::prefs::{
    ColumnId, FavoriteKind, InspectorPosition, UiPreferences, clamp_column_width,
    clamp_inspector_height, clamp_inspector_width, clamp_sidebar_width, save_preferences,
};
use crate::shell::{DeviceKind, ShellSection};
use crate::theme::{MAX_OPEN_WINDOWS, ThemeMode, WindowKind, metrics, motion};

/// Unknown-application id for local clients without attribution (`applications.mjs`).
pub const UNKNOWN_APPLICATION_ID: &str = "\u{0}unknown";
/// Maximum extra filter conditions (`MAX_EXTRA_CONDITIONS = 7`, so 8 in total).
pub const MAX_EXTRA_CONDITIONS: usize = 7;
/// Domain tree path depth and busiest-children cap.
pub const DOMAIN_TREE_DEPTH: usize = 2;
pub const DOMAIN_TREE_MAX_CHILDREN: usize = 40;

// ---------------------------------------------------------------------------
// Filter model
// ---------------------------------------------------------------------------

/// Sidebar Library selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Library {
    #[default]
    All,
    Sse,
    Pinned,
    /// Captures the user saved to the sidebar (kept through Clear).
    Saved,
}

impl Library {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All requests",
            Self::Sse => "SSE",
            Self::Pinned => "Pinned",
            Self::Saved => "Saved",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    Http,
    Https,
    Sse,
}

impl Protocol {
    pub const ALL: [Protocol; 3] = [Self::Http, Self::Https, Self::Sse];
    pub fn label(self) -> &'static str {
        match self {
            Self::Http => "HTTP",
            Self::Https => "HTTPS",
            Self::Sse => "SSE",
        }
    }
}

/// Quick-filter content types (`contentTypes`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentType {
    Json,
    Form,
    Xml,
    Js,
    Css,
    Document,
    Media,
    Other,
}

impl ContentType {
    pub const ALL: [ContentType; 8] = [
        Self::Json,
        Self::Form,
        Self::Xml,
        Self::Js,
        Self::Css,
        Self::Document,
        Self::Media,
        Self::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Form => "form",
            Self::Xml => "xml",
            Self::Js => "js",
            Self::Css => "css",
            Self::Document => "document",
            Self::Media => "media",
            Self::Other => "other",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Form => "Form",
            Self::Xml => "XML",
            Self::Js => "JS",
            Self::Css => "CSS",
            Self::Document => "Document",
            Self::Media => "Media",
            Self::Other => "Other",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuickFilters {
    pub protocols: Vec<Protocol>,
    pub content_types: Vec<ContentType>,
    /// Status families 1..=5.
    pub statuses: Vec<u8>,
    pub tls_errors_only: bool,
}

impl QuickFilters {
    pub fn is_empty(&self) -> bool {
        self.protocols.is_empty()
            && self.content_types.is_empty()
            && self.statuses.is_empty()
            && !self.tls_errors_only
    }

    pub fn toggle_protocol(&mut self, value: Protocol) {
        toggle_in(&mut self.protocols, value);
    }
    pub fn toggle_content_type(&mut self, value: ContentType) {
        toggle_in(&mut self.content_types, value);
    }
    pub fn toggle_status(&mut self, value: u8) {
        toggle_in(&mut self.statuses, value);
    }
}

fn toggle_in<T: PartialEq>(list: &mut Vec<T>, value: T) {
    if let Some(at) = list.iter().position(|v| *v == value) {
        list.remove(at);
    } else {
        list.push(value);
    }
}

/// Filter bar search scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SearchScope {
    #[default]
    Url,
    Request,
    Response,
    Event,
}

impl SearchScope {
    pub const ALL: [SearchScope; 4] = [Self::Url, Self::Request, Self::Response, Self::Event];
    pub fn as_api(self) -> &'static str {
        match self {
            Self::Url => "url",
            Self::Request => "request",
            Self::Response => "response",
            Self::Event => "event",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Url => "URL",
            Self::Request => "Request",
            Self::Response => "Response",
            Self::Event => "SSE events",
        }
    }
    pub fn placeholder(self) -> &'static str {
        match self {
            Self::Url => "Filter by URL…",
            Self::Request => "Search request headers and bodies…",
            Self::Response => "Search response headers and bodies…",
            Self::Event => "Search SSE event data…",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MatchMode {
    #[default]
    Contains,
    NotContains,
    Equals,
    StartsWith,
    EndsWith,
    Wildcard,
}

impl MatchMode {
    pub const ALL: [MatchMode; 6] = [
        Self::Contains,
        Self::NotContains,
        Self::Equals,
        Self::StartsWith,
        Self::EndsWith,
        Self::Wildcard,
    ];
    pub fn as_api(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::NotContains => "not_contains",
            Self::Equals => "equals",
            Self::StartsWith => "starts_with",
            Self::EndsWith => "ends_with",
            Self::Wildcard => "wildcard",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Contains => "Contains",
            Self::NotContains => "Does not contain",
            Self::Equals => "Equals",
            Self::StartsWith => "Starts with",
            Self::EndsWith => "Ends with",
            Self::Wildcard => "Wildcard",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Joiner {
    #[default]
    And,
    Or,
}

impl Joiner {
    pub fn as_api(self) -> &'static str {
        match self {
            Self::And => "and",
            Self::Or => "or",
        }
    }
}

/// One extra compound condition row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExtraCondition {
    pub joiner: Joiner,
    pub scope: SearchScope,
    pub mode: MatchMode,
    /// Max 1024 chars.
    pub text: String,
}

/// Filter bar state; `matching_ids` is the engine search result for the current query.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchState {
    pub open: bool,
    pub scope: SearchScope,
    pub mode: MatchMode,
    pub text: String,
    pub conditions: Vec<ExtraCondition>,
    pub matching_ids: Option<HashSet<String>>,
    /// The query that produced the current `matching_ids`/`warning`/`error` (settled result).
    pub settled_request: Option<crate::bridge::SearchRequest>,
    /// Whether a slow user-initiated query change should display the quiet searching indicator.
    /// Background re-evaluations caused by new traffic (same query) never set this.
    pub searching: bool,
    pub error: Option<String>,
    pub warning: Option<String>,
}

impl SearchState {
    pub fn any_conditions(&self) -> bool {
        !self.text.trim().is_empty() || self.conditions.iter().any(|c| !c.text.trim().is_empty())
    }

    /// Returns `true` when the engine has already returned a result for the current query.
    #[must_use]
    pub fn is_settled_for_current(&self) -> bool {
        self.any_conditions() && self.settled_request.as_ref() == Some(&self.request())
    }

    /// Returns `true` when search conditions are active and no result has ever settled yet
    /// (for example immediately after typing the first query from an unfiltered view).
    #[must_use]
    pub fn is_initial_pending(&self) -> bool {
        self.any_conditions() && self.matching_ids.is_none() && self.error.is_none()
    }

    /// Returns `true` when the UI should display a quiet searching indicator: only for a
    /// user-initiated query change that has exceeded the indicator delay, never for background
    /// re-evaluations of an already-settled query.
    #[must_use]
    pub fn show_searching_indicator(&self) -> bool {
        self.searching && self.any_conditions() && !self.is_settled_for_current()
    }

    /// Reset engine search results and status while leaving input text/scope/mode intact.
    pub fn clear_results(&mut self) {
        self.matching_ids = None;
        self.settled_request = None;
        self.searching = false;
        self.warning = None;
        self.error = None;
    }

    /// Apply a completed engine search response for `sent`. Returns `true` if any observable
    /// search state changed (so identical background refreshes avoid redundant redraws).
    pub fn apply_result(
        &mut self,
        sent: crate::bridge::SearchRequest,
        result: Result<crate::bridge::SearchResponse, String>,
    ) -> bool {
        if self.request() != sent {
            return false;
        }
        let prev_ids = self.matching_ids.clone();
        let prev_settled = self.settled_request.clone();
        let prev_searching = self.searching;
        let prev_warning = self.warning.clone();
        let prev_error = self.error.clone();

        self.searching = false;
        self.settled_request = Some(sent);
        match result {
            Ok(response) => {
                self.matching_ids = Some(response.ids.into_iter().collect::<HashSet<_>>());
                self.warning = response.warning;
                self.error = None;
            }
            Err(error) => {
                self.matching_ids = Some(HashSet::new());
                self.error = Some(error);
            }
        }

        self.matching_ids != prev_ids
            || self.settled_request != prev_settled
            || self.searching != prev_searching
            || self.warning != prev_warning
            || self.error != prev_error
    }

    pub fn can_add_condition(&self) -> bool {
        self.conditions.len() < MAX_EXTRA_CONDITIONS
    }

    pub fn add_condition(&mut self) -> bool {
        if !self.can_add_condition() {
            return false;
        }
        self.conditions.push(ExtraCondition::default());
        true
    }

    /// Esc in the filter bar: clear text first, then close.
    pub fn dismiss(&mut self) {
        if !self.text.is_empty() {
            self.text.clear();
            if !self.any_conditions() {
                self.clear_results();
            } else {
                self.matching_ids = None;
                self.settled_request = None;
                self.searching = false;
            }
        } else {
            self.open = false;
        }
    }

    /// Build the bridge request for the current query.
    pub fn request(&self) -> crate::bridge::SearchRequest {
        crate::bridge::SearchRequest {
            scope: self.scope.as_api().into(),
            mode: self.mode.as_api().into(),
            query: self.text.trim().into(),
            conditions: self
                .conditions
                .iter()
                .map(|c| streamglass_core::SearchCondition {
                    joiner: c.joiner.as_api().into(),
                    scope: c.scope.as_api().into(),
                    mode: c.mode.as_api().into(),
                    filter: c.text.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DomainFilter {
    pub host: String,
    /// `/seg[/seg]` prefix within the host.
    pub path: Option<String>,
}

impl DomainFilter {
    pub fn label(&self) -> String {
        format!("{}{}", self.host, self.path.as_deref().unwrap_or(""))
    }
}

/// Everything that narrows the traffic table (none of it is persisted).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrafficFilters {
    pub library: Library,
    /// `None` = "All devices".
    pub device: Option<String>,
    pub application: Option<String>,
    pub domain: Option<DomainFilter>,
    pub quick: QuickFilters,
    pub search: SearchState,
    pub sidebar_query: String,
    pub applied_view_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    pub fn glyph(self) -> &'static str {
        match self {
            Self::Asc => "↑",
            Self::Desc => "↓",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortState {
    pub column: ColumnId,
    pub direction: SortDirection,
}

// ---------------------------------------------------------------------------
// Row helpers (pure)
// ---------------------------------------------------------------------------

/// Minimal WHATWG-like URL split (enough for host/path columns and the domain tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub scheme: String,
    /// `hostname[:port]` with default ports removed (`URL.host`).
    pub host: String,
    pub hostname: String,
    pub port: Option<u16>,
    /// Never empty: at least `/`.
    pub pathname: String,
    /// `?query` or empty.
    pub search: String,
}

impl ParsedUrl {
    pub fn segments(&self) -> Vec<&str> {
        self.pathname.split('/').filter(|s| !s.is_empty()).collect()
    }
}

pub fn parse_url(url: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty()
        || !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let tail = &rest[end..];
    let authority = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let (hostname, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let close = stripped.find(']')?;
        let host = format!("[{}]", &stripped[..close]);
        let port = stripped[close + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse().ok());
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() => (h.to_string(), Some(p.parse::<u16>().ok()?)),
            Some((h, _)) => (h.to_string(), None),
            None => (authority.to_string(), None),
        }
    };
    if hostname.is_empty() {
        return None;
    }
    let hostname = hostname.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    };
    let port = port.filter(|p| Some(*p) != default_port);
    let host = match port {
        Some(p) => format!("{hostname}:{p}"),
        None => hostname.clone(),
    };
    let tail = tail.split('#').next().unwrap_or("");
    let (path, query) = tail.split_once('?').unwrap_or((tail, ""));
    let pathname = if path.is_empty() {
        "/".to_string()
    } else {
        path.to_string()
    };
    let search = if query.is_empty() {
        String::new()
    } else {
        format!("?{query}")
    };
    Some(ParsedUrl {
        scheme,
        host,
        hostname,
        port,
        pathname,
        search,
    })
}

pub fn is_tunnel(row: &StateRow) -> bool {
    row.kind == "tunnel"
}

fn starts_with_ascii_ignore_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn contains_ascii_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.len() < needle.len() {
        return false;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// `isSSE` for summary rows (tunnels never are).
pub fn is_sse(row: &StateRow) -> bool {
    !is_tunnel(row)
        && (row.is_sse
            || row.event_count > 0
            || contains_ascii_ignore_case(&row.response_content_type, "text/event-stream"))
}

pub fn protocol(row: &StateRow) -> Protocol {
    if is_tunnel(row) || starts_with_ascii_ignore_case(&row.url, "https:") {
        Protocol::Https
    } else {
        Protocol::Http
    }
}

/// HTTPS state of a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SslState {
    /// Opaque tunnel (`Lock`).
    Encrypted,
    /// Decrypted HTTPS (`LockOpen`).
    Inspected,
    /// Plain HTTP (`—`).
    Plain,
}

impl SslState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Encrypted => "encrypted",
            Self::Inspected => "inspected",
            Self::Plain => "plain",
        }
    }
}

pub fn ssl_state(row: &StateRow) -> SslState {
    if is_tunnel(row) || row.is_encrypted == Some(true) {
        SslState::Encrypted
    } else if row.ssl_inspected == Some(true) || starts_with_ascii_ignore_case(&row.url, "https:") {
        SslState::Inspected
    } else {
        SslState::Plain
    }
}

/// `statusClass`: `Some(1..=5)` for codes 100..600, none for tunnels.
pub fn status_class(row: &StateRow) -> Option<u8> {
    if is_tunnel(row) {
        return None;
    }
    let code = row.status_code?;
    (100..600).contains(&code).then_some((code / 100) as u8)
}

fn mime(summary: &str) -> String {
    summary
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// `classifyMime` from `traffic-preferences.mjs` (the renderer's buckets, not the engine's).
pub fn classify_mime(mime: &str) -> ContentType {
    let is = |prefixes: &[&str]| prefixes.iter().any(|p| mime.starts_with(p));
    if is(&["image/", "audio/", "video/"]) || mime == "application/ogg" {
        return ContentType::Media;
    }
    if mime == "application/x-www-form-urlencoded" || mime == "multipart/form-data" {
        return ContentType::Form;
    }
    if mime == "application/json" || mime == "text/json" || mime.ends_with("+json") {
        return ContentType::Json;
    }
    if mime == "text/html" || mime == "application/xhtml+xml" {
        return ContentType::Document;
    }
    if mime == "application/xml" || mime == "text/xml" || mime.ends_with("+xml") {
        return ContentType::Xml;
    }
    if mime == "text/css" {
        return ContentType::Css;
    }
    let js = ["javascript", "ecmascript", "x-javascript", "x-ecmascript"];
    if let Some((top, sub)) = mime.split_once('/')
        && (top == "application" || top == "text")
        && js.contains(&sub)
    {
        return ContentType::Js;
    }
    let office = [
        "application/pdf",
        "application/rtf",
        "application/msword",
        "application/vnd.ms-excel",
        "application/vnd.ms-powerpoint",
    ];
    if (mime.starts_with("text/") && mime != "text/event-stream")
        || office.contains(&mime)
        || mime.starts_with("application/vnd.openxmlformats-officedocument.")
        || mime.starts_with("application/vnd.oasis.opendocument.")
    {
        return ContentType::Document;
    }
    ContentType::Other
}

/// `recordContentTypes` for a summary row.
pub fn record_content_types(row: &StateRow) -> Vec<ContentType> {
    if is_tunnel(row) || row.is_encrypted == Some(true) {
        return Vec::new();
    }
    let request = mime(&row.request_content_type);
    let response = mime(&row.response_content_type);
    let mut types = vec![classify_mime(if response.is_empty() {
        &request
    } else {
        &response
    })];
    if is_sse(row) && row.has_json_events && !types.contains(&ContentType::Json) {
        if types[0] == ContentType::Other {
            types[0] = ContentType::Json;
        } else {
            types.push(ContentType::Json);
        }
    }
    if classify_mime(&request) == ContentType::Form && !types.contains(&ContentType::Form) {
        types.push(ContentType::Form);
    }
    types
}

/// `matchesQuickFilters` (OR within a group, AND across groups) plus the TLS-errors toggle.
pub fn matches_quick_filters(row: &StateRow, quick: &QuickFilters) -> bool {
    let protocol_ok = quick.protocols.is_empty()
        || quick.protocols.contains(&protocol(row))
        || (quick.protocols.contains(&Protocol::Sse) && is_sse(row));
    let status_ok = quick.statuses.is_empty()
        || (!is_tunnel(row)
            && quick
                .statuses
                .contains(&((row.status_code.unwrap_or(0) / 100) as u8)));
    let type_ok = quick.content_types.is_empty()
        || record_content_types(row)
            .iter()
            .any(|t| quick.content_types.contains(t));
    let tls_ok = !quick.tls_errors_only || row.tls_failure.is_some();
    protocol_ok && status_ok && type_ok && tls_ok
}

pub fn matches_library(row: &StateRow, library: Library) -> bool {
    match library {
        Library::All => true,
        Library::Sse => is_sse(row),
        Library::Pinned => row.pinned,
        Library::Saved => row.saved,
    }
}

/// Effective device key (`deviceId ?? device`).
pub fn row_device_id(row: &StateRow) -> &str {
    row.device_id.as_deref().unwrap_or(&row.device)
}

/// `recordApplicationId`.
pub fn record_application_id(row: &StateRow) -> Option<String> {
    match row
        .application
        .as_ref()
        .and_then(|a| a.id.as_deref())
        .filter(|id| !id.is_empty())
    {
        Some(id) => Some(id.to_string()),
        None if row.client_is_local == Some(true) => Some(UNKNOWN_APPLICATION_ID.to_string()),
        None => None,
    }
}

/// Lowercased host (port stripped) and path segments, as `domain-tree.mjs` `parse`.
pub fn record_host_segments(row: &StateRow) -> (String, Vec<String>) {
    let mut host = row
        .host
        .as_deref()
        .map(|h| h.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mut segments = Vec::new();
    if !is_tunnel(row)
        && let Some(parsed) = parse_url(&row.url)
    {
        if host.is_empty() {
            host = parsed.hostname.clone();
        }
        segments = parsed.segments().into_iter().map(str::to_string).collect();
    }
    if host.is_empty() {
        let without_scheme = match row.url.split_once("://") {
            Some((scheme, rest))
                if !scheme.is_empty()
                    && scheme
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c)) =>
            {
                rest
            }
            _ => row.url.as_str(),
        };
        host = without_scheme
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
    }
    (strip_port(&host).to_string(), segments)
}

fn strip_port(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((h, p))
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && !h.contains(':') =>
        {
            h
        }
        Some((h, p))
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && h.ends_with(']') =>
        {
            h
        }
        _ => host,
    }
}

pub fn matches_domain(row: &StateRow, filter: Option<&DomainFilter>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    let (host, segments) = record_host_segments(row);
    if host != filter.host {
        return false;
    }
    let Some(path) = &filter.path else {
        return true;
    };
    let wanted: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    wanted.len() <= segments.len() && wanted.iter().zip(&segments).all(|(w, s)| *w == s)
}

/// Sortable/displayable cell value.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    Number(f64),
    Text(String),
}

impl CellValue {
    pub fn as_text(&self) -> String {
        match self {
            Self::Number(n) => {
                if n.fract() == 0.0 {
                    format!("{n:.0}")
                } else {
                    n.to_string()
                }
            }
            Self::Text(t) => t.clone(),
        }
    }
}

enum SortKey {
    Number(f64),
    Text(String),
}

impl SortKey {
    fn from_cell(cell: CellValue) -> Self {
        match cell {
            CellValue::Number(n) => Self::Number(n),
            CellValue::Text(t) => Self::Text(t.to_lowercase()),
        }
    }

    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            (Self::Number(n), Self::Text(b)) => {
                CellValue::Number(*n).as_text().to_lowercase().cmp(b)
            }
            (Self::Text(a), Self::Number(n)) => {
                a.cmp(&CellValue::Number(*n).as_text().to_lowercase())
            }
        }
    }
}

fn cmp_opt_sort_key(
    left: &Option<SortKey>,
    right: &Option<SortKey>,
    direction: SortDirection,
) -> std::cmp::Ordering {
    match (left, right) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(l), Some(r)) => {
            let order = l.cmp(r);
            if direction == SortDirection::Desc {
                order.reverse()
            } else {
                order
            }
        }
    }
}

/// `startedAtMs`: seconds (abs < 1e12) are converted to ms.
pub fn started_at_ms(value: f64) -> Option<f64> {
    if !value.is_finite() {
        return None;
    }
    let ms = if value.abs() < 1e12 {
        (value * 1000.0).round()
    } else {
        value
    };
    (ms.abs() <= 8.64e15).then_some(ms)
}

/// `requestTime`: local `HH:MM:SS.mmm`, `—` when missing.
pub fn format_request_time(started_at: f64) -> String {
    use chrono::TimeZone as _;
    let Some(ms) = started_at_ms(started_at) else {
        return "—".into();
    };
    match chrono::Local.timestamp_millis_opt(ms as i64).single() {
        Some(time) => time.format("%H:%M:%S%.3f").to_string(),
        None => "—".into(),
    }
}

/// `formatDuration`: `x.xx ms` below one second, else `x.xx s`.
pub fn format_duration(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{:.2} s", ms / 1000.0)
    } else {
        format!("{ms:.2} ms")
    }
}

/// Format one custom-field entry (`name = value` or `name = value +N`).
pub fn format_custom_field_chip(field: &serde_json::Value) -> Option<String> {
    let name = field.get("name")?.as_str()?;
    let values = field.get("values").and_then(|v| v.as_array());
    let first = values
        .and_then(|v| v.first())
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string())
        })
        .or_else(|| {
            field.get("value").map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string())
            })
        })?;
    let extra = values.map(|v| v.len().saturating_sub(1)).unwrap_or(0);
    Some(if extra > 0 {
        format!("{name} = {first} +{extra}")
    } else {
        format!("{name} = {first}")
    })
}

/// Custom field chips text (`fieldsColumnValue`): `name = value` joined by spaces.
pub fn fields_column_value(row: &StateRow) -> Option<String> {
    let fields = row.fields.as_ref()?;
    let chips: Vec<String> = fields.iter().filter_map(format_custom_field_chip).collect();
    (!chips.is_empty()).then(|| chips.join(" "))
}

/// `columnValue`.
pub fn column_value(row: &StateRow, column: ColumnId) -> Option<CellValue> {
    use CellValue::*;
    match column {
        ColumnId::Host | ColumnId::Path => {
            let url = parse_url(&row.url)?;
            Some(Text(if column == ColumnId::Host {
                url.host
            } else {
                format!("{}{}", url.pathname, url.search)
            }))
        }
        ColumnId::Ssl => Some(Text(ssl_state(row).as_str().into())),
        ColumnId::Events => Some(Number(row.event_count as f64)),
        ColumnId::Fields => fields_column_value(row).map(Text),
        ColumnId::Time => started_at_ms(row.started_at).map(Number),
        ColumnId::Request => Some(Text(row.url.clone())),
        ColumnId::Status => row.status_code.map(|s| Number(s as f64)),
        ColumnId::Duration => row.duration_ms.map(Number),
        ColumnId::ServerTime => row.server_ms.map(Number),
        ColumnId::Device => {
            Some(Text(row_device_id(row).to_string())).filter(|v| v != &Text(String::new()))
        }
        ColumnId::Application => row
            .application
            .as_ref()
            .and_then(|a| a.name.clone())
            .map(Text),
        ColumnId::Protocol => Some(Text(protocol(row).label().into())),
        ColumnId::Method => Some(Text(row.method.clone())),
        ColumnId::Id => row.seq.map(|seq| Number(seq as f64)),
    }
}

/// `sortRecords`: stable; missing values always sort last regardless of direction.
/// Extracts sort keys once per row (Schwartzian transform) to avoid repeated URL/string parsing.
pub fn sort_rows<'a>(rows: &mut [&'a StateRow], column: ColumnId, direction: SortDirection) {
    let mut keyed: Vec<(usize, Option<SortKey>)> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (i, column_value(row, column).map(SortKey::from_cell)))
        .collect();
    keyed.sort_by(|(_, left), (_, right)| cmp_opt_sort_key(left, right, direction));
    let snapshot: Vec<&'a StateRow> = rows.to_vec();
    for (slot, (orig_ix, _)) in rows.iter_mut().zip(keyed) {
        *slot = snapshot[orig_ix];
    }
}

fn sort_filtered_indices<R: Borrow<StateRow>>(
    rows: &[R],
    indices: &[usize],
    column: ColumnId,
    direction: SortDirection,
) -> Vec<usize> {
    let mut keyed: Vec<(usize, Option<SortKey>)> = indices
        .iter()
        .map(|&ix| {
            (
                ix,
                column_value(rows[ix].borrow(), column).map(SortKey::from_cell),
            )
        })
        .collect();
    keyed.sort_by(|(_, left), (_, right)| cmp_opt_sort_key(left, right, direction));
    keyed.into_iter().map(|(ix, _)| ix).collect()
}

// ---------------------------------------------------------------------------
// Domain tree
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainNode {
    pub host: String,
    /// `None` for host rows; `/a` or `/a/b` for path rows.
    pub path: Option<String>,
    pub label: String,
    pub count: usize,
    /// Encrypted/tunnel request count (host rows only).
    pub encrypted: Option<usize>,
    pub children: Vec<DomainNode>,
    /// Paths beyond the 40 busiest ("+N more paths").
    pub more: usize,
}

impl DomainNode {
    pub fn filter(&self) -> DomainFilter {
        DomainFilter {
            host: self.host.clone(),
            path: self.path.clone(),
        }
    }
}

/// One counted node of the domain tree: a host, or a path prefix below it.
#[derive(Debug, Clone, Default)]
struct AggNode {
    /// Display label (`/seg` for path nodes; unused for hosts, which use their map key).
    label: String,
    count: usize,
    /// Encrypted/tunnel request count (host nodes only).
    encrypted: usize,
    kids: BTreeMap<String, AggNode>,
}

/// Running per-host / per-path request counts behind the sidebar domain tree.
///
/// Rows are added and removed individually, so a snapshot that only appends a few rows costs a few
/// URL parses plus a walk over the (small) node set, never a re-parse of every retained row.
#[derive(Debug, Clone, Default)]
pub struct DomainAgg {
    hosts: BTreeMap<String, AggNode>,
}

impl DomainAgg {
    /// Aggregate `rows` from scratch.
    pub fn from_rows<'a>(rows: impl IntoIterator<Item = &'a StateRow>) -> Self {
        let mut agg = Self::default();
        for row in rows {
            agg.add(row);
        }
        agg
    }

    /// Count one row.
    pub fn add(&mut self, row: &StateRow) {
        let (host, segments) = record_host_segments(row);
        if host.is_empty() {
            return;
        }
        let node = self.hosts.entry(host.clone()).or_default();
        node.count += 1;
        if is_tunnel(row) || row.is_encrypted == Some(true) {
            node.encrypted += 1;
        }
        let mut parent = node;
        for i in 0..DOMAIN_TREE_DEPTH.min(segments.len()) {
            let path = format!("/{}", segments[..=i].join("/"));
            let child = parent.kids.entry(path).or_default();
            if child.count == 0 {
                child.label = format!("/{}", segments[i]);
            }
            child.count += 1;
            parent = child;
        }
    }

    /// Un-count a row previously passed to [`Self::add`] (same host, URL and kind).
    pub fn remove(&mut self, row: &StateRow) {
        let (host, segments) = record_host_segments(row);
        if host.is_empty() {
            return;
        }
        let Some(node) = self.hosts.get_mut(&host) else {
            return;
        };
        node.count = node.count.saturating_sub(1);
        if is_tunnel(row) || row.is_encrypted == Some(true) {
            node.encrypted = node.encrypted.saturating_sub(1);
        }
        if node.count == 0 {
            self.hosts.remove(&host);
            return;
        }
        let mut parent = node;
        for i in 0..DOMAIN_TREE_DEPTH.min(segments.len()) {
            let path = format!("/{}", segments[..=i].join("/"));
            let Some(child) = parent.kids.get_mut(&path) else {
                return;
            };
            child.count = child.count.saturating_sub(1);
            if child.count == 0 {
                parent.kids.remove(&path);
                return;
            }
            parent = parent.kids.get_mut(&path).expect("child kept above");
        }
    }

    /// Whether `a` and `b` contribute differently to the tree.
    #[must_use]
    pub fn contribution_differs(a: &StateRow, b: &StateRow) -> bool {
        a.url != b.url
            || a.host != b.host
            || a.kind != b.kind
            || (a.is_encrypted == Some(true)) != (b.is_encrypted == Some(true))
    }

    /// Build the display tree, skipping `hidden` hosts: each level keeps the 40 busiest
    /// children, ordered by label.
    #[must_use]
    pub fn tree(&self, hidden: &HashSet<String>) -> Vec<DomainNode> {
        fn finish(
            host: &str,
            path: Option<&str>,
            label: &str,
            node: &AggNode,
            encrypted: Option<usize>,
        ) -> DomainNode {
            let mut sorted: Vec<(&String, &AggNode)> = node.kids.iter().collect();
            sorted.sort_by(|a, b| {
                b.1.count
                    .cmp(&a.1.count)
                    .then_with(|| a.1.label.cmp(&b.1.label))
            });
            let total = sorted.len();
            sorted.truncate(DOMAIN_TREE_MAX_CHILDREN);
            sorted.sort_by(|a, b| a.1.label.cmp(&b.1.label));
            let kept = sorted.len();
            DomainNode {
                host: host.to_string(),
                path: path.map(str::to_string),
                label: label.to_string(),
                count: node.count,
                encrypted,
                children: sorted
                    .into_iter()
                    .map(|(child_path, child)| {
                        finish(host, Some(child_path), &child.label, child, None)
                    })
                    .collect(),
                more: total - kept,
            }
        }
        self.hosts
            .iter()
            .filter(|(host, _)| !hidden.contains(*host))
            .map(|(host, node)| finish(host, None, host, node, Some(node.encrypted)))
            .collect()
    }
}

/// `buildDomainTree(records, {depth: 2, hidden})`: hosts by name; each level keeps the 40
/// busiest children, then orders them by label so rows do not move as traffic arrives.
pub fn build_domain_tree<'a>(
    rows: impl IntoIterator<Item = &'a StateRow>,
    hidden: &HashSet<String>,
) -> Vec<DomainNode> {
    DomainAgg::from_rows(rows).tree(hidden)
}

/// `filterHostNodes`: sidebar query matches host names only.
pub fn filter_host_nodes(tree: Vec<DomainNode>, query: &str) -> Vec<DomainNode> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        tree
    } else {
        tree.into_iter()
            .filter(|n| n.host.contains(&needle))
            .collect()
    }
}

/// `matchesSidebar`: case-insensitive substring over any text; empty query matches all.
pub fn matches_sidebar(query: &str, texts: &[&str]) -> bool {
    let needle = query.trim().to_lowercase();
    needle.is_empty() || texts.iter().any(|t| t.to_lowercase().contains(&needle))
}

// ---------------------------------------------------------------------------
// Applications & devices
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationEntry {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// `data:image/png;base64,...` when the engine provided one.
    pub icon: Option<String>,
    pub count: usize,
}

/// Borrowed form of [`record_application_id`]; avoids allocating per row.
fn application_id_ref(row: &StateRow) -> Option<&str> {
    match row
        .application
        .as_ref()
        .and_then(|a| a.id.as_deref())
        .filter(|id| !id.is_empty())
    {
        Some(id) => Some(id),
        None if row.client_is_local == Some(true) => Some(UNKNOWN_APPLICATION_ID),
        None => None,
    }
}

/// `trafficApplications`: by name, the unknown bucket last.
pub fn traffic_applications<R: Borrow<StateRow>>(
    rows: &[R],
    icons: &HashMap<String, String>,
) -> Vec<ApplicationEntry> {
    let mut map: HashMap<&str, ApplicationEntry> = HashMap::new();
    for row in rows {
        let row = row.borrow();
        let Some(id) = application_id_ref(row) else {
            continue;
        };
        let app = row.application.as_ref();
        let entry = map.entry(id).or_insert_with(|| ApplicationEntry {
            id: id.to_string(),
            name: app
                .and_then(|a| a.name.clone())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "Unknown app".into()),
            kind: app
                .and_then(|a| a.kind.clone())
                .filter(|k| !k.is_empty())
                .unwrap_or_else(|| "application".into()),
            icon: None,
            count: 0,
        });
        entry.count += 1;
        if entry.icon.is_none() {
            entry.icon = icons
                .get(id)
                .or_else(|| app.and_then(|a| a.icon.as_ref()))
                .filter(|i| i.starts_with("data:image/png;base64,"))
                .cloned();
        }
    }
    let mut out: Vec<ApplicationEntry> = map.into_values().collect();
    out.sort_by(|a, b| {
        match (
            a.id == UNKNOWN_APPLICATION_ID,
            b.id == UNKNOWN_APPLICATION_ID,
        ) {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => a
                .name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.id.cmp(&b.id)),
        }
    });
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEntry {
    pub id: String,
    /// `android | ios | mac | generic`.
    pub platform: String,
    /// Engine-supplied name for simulators/emulators.
    pub name: Option<String>,
}

/// `isAddressDevice`: only client addresses go to reverse DNS.
/// Returns `true` when `id` is a loopback address (`127.0.0.1`, `127.*`, `::1`, or `localhost`)
/// representing traffic originating from this Mac.
#[must_use]
pub fn is_loopback_device_id(id: &str) -> bool {
    let trimmed = id.trim();
    matches!(trimmed, "127.0.0.1" | "::1")
        || trimmed.eq_ignore_ascii_case("localhost")
        || trimmed.starts_with("127.")
}

pub fn is_address_device(id: &str) -> bool {
    !(id.starts_with("ios-simulator:")
        || id.starts_with("android-emulator:")
        || id.starts_with("android-device:"))
}

/// `trafficDevices`.
pub fn traffic_devices<R: Borrow<StateRow>>(rows: &[R]) -> Vec<DeviceEntry> {
    let mut order: Vec<&str> = Vec::new();
    let mut info: HashMap<&str, (HashSet<&str>, Option<&str>)> = HashMap::new();
    for row in rows {
        let row = row.borrow();
        let id = row_device_id(row);
        if id.is_empty() {
            continue;
        }
        let entry = info.entry(id).or_insert_with(|| {
            order.push(id);
            (HashSet::new(), None)
        });
        if let Some(platform) = row.device_platform.as_deref()
            && matches!(platform, "android" | "ios" | "mac")
        {
            entry.0.insert(platform);
        }
        if row.device_id.is_some()
            && let Some(name) = row.device_name.as_deref().filter(|n| !n.is_empty())
            && entry.1.is_none()
        {
            entry.1 = Some(name);
        }
    }
    order
        .into_iter()
        .map(|id| {
            let (platforms, name) = info.remove(id).unwrap_or_default();
            let platform = if platforms.len() == 1 {
                platforms.into_iter().next().unwrap_or_default().to_string()
            } else {
                "generic".to_string()
            };
            DeviceEntry {
                id: id.to_string(),
                platform,
                name: name.map(str::to_string),
            }
        })
        .collect()
}

/// Newest-first row order of the engine snapshot: `started_at` descending, ties by id descending.
pub(crate) fn row_order(a: &StateRow, b: &StateRow) -> std::cmp::Ordering {
    b.started_at
        .total_cmp(&a.started_at)
        .then_with(|| b.id.cmp(&a.id))
}

/// Rows are strictly newest first (the order the engine produces).
pub(crate) fn rows_newest_first<R: Borrow<StateRow>>(rows: &[R]) -> bool {
    rows.windows(2)
        .all(|w| row_order(w[0].borrow(), w[1].borrow()) == std::cmp::Ordering::Less)
}

#[derive(Debug, Clone, Copy)]
struct TotalF64(f64);

impl PartialEq for TotalF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == std::cmp::Ordering::Equal
    }
}
impl Eq for TotalF64 {}
impl PartialOrd for TotalF64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TotalF64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

/// Rows of one device, ordered so the scan-order-first row is the largest key.
type DeviceRowKey = (TotalF64, String);

#[derive(Debug, Clone, Default)]
struct DeviceBucket {
    /// Every row of the device; the largest key is its newest row (first in scan order).
    rows: BTreeSet<DeviceRowKey>,
    /// Rows per `android | ios | mac` platform.
    platforms: [usize; 3],
    /// Rows that carry an engine device id and a non-empty name; the largest key's name wins.
    named: BTreeMap<DeviceRowKey, String>,
    /// Multiset of row start times (non-finite counted as 0), for the first request time.
    times: BTreeMap<TotalF64, usize>,
}

/// Running per-device summary of newest-first rows: the incremental form of [`traffic_devices`]
/// and of the first-request times behind [`stable_device_order`]. It is only meaningful for rows
/// in engine order, and is trusted only while `version` matches the store's row version.
#[derive(Debug, Clone, Default)]
pub(crate) struct DeviceAgg {
    buckets: HashMap<String, DeviceBucket>,
    version: Option<u64>,
}

fn platform_slot(platform: Option<&str>) -> Option<usize> {
    match platform {
        Some("android") => Some(0),
        Some("ios") => Some(1),
        Some("mac") => Some(2),
        _ => None,
    }
}

impl DeviceAgg {
    pub(crate) fn from_rows<'a>(
        rows: impl IntoIterator<Item = &'a StateRow>,
        version: u64,
    ) -> Self {
        let mut agg = Self::default();
        for row in rows {
            agg.add(row);
        }
        agg.version = Some(version);
        agg
    }

    pub(crate) fn valid_for(&self, version: u64) -> bool {
        self.version == Some(version)
    }

    pub(crate) fn stamp(&mut self, version: u64) {
        self.version = Some(version);
    }

    pub(crate) fn add(&mut self, row: &StateRow) {
        let id = row_device_id(row);
        if id.is_empty() {
            return;
        }
        let bucket = match self.buckets.get_mut(id) {
            Some(bucket) => bucket,
            None => self.buckets.entry(id.to_string()).or_default(),
        };
        let key = (TotalF64(row.started_at), row.id.clone());
        if let Some(slot) = platform_slot(row.device_platform.as_deref()) {
            bucket.platforms[slot] += 1;
        }
        if row.device_id.is_some()
            && let Some(name) = row.device_name.as_deref().filter(|n| !n.is_empty())
        {
            bucket.named.insert(key.clone(), name.to_string());
        }
        let at = if row.started_at.is_finite() {
            row.started_at
        } else {
            0.0
        };
        *bucket.times.entry(TotalF64(at)).or_insert(0) += 1;
        bucket.rows.insert(key);
    }

    pub(crate) fn remove(&mut self, row: &StateRow) {
        let id = row_device_id(row);
        if id.is_empty() {
            return;
        }
        let Some(bucket) = self.buckets.get_mut(id) else {
            return;
        };
        let key = (TotalF64(row.started_at), row.id.clone());
        if !bucket.rows.remove(&key) {
            return;
        }
        if let Some(slot) = platform_slot(row.device_platform.as_deref()) {
            bucket.platforms[slot] = bucket.platforms[slot].saturating_sub(1);
        }
        bucket.named.remove(&key);
        let at = if row.started_at.is_finite() {
            row.started_at
        } else {
            0.0
        };
        if let Some(count) = bucket.times.get_mut(&TotalF64(at)) {
            *count -= 1;
            if *count == 0 {
                bucket.times.remove(&TotalF64(at));
            }
        }
        if bucket.rows.is_empty() {
            self.buckets.remove(id);
        }
    }

    /// Same list as [`traffic_devices`] over the rows this was built from.
    pub(crate) fn devices(&self) -> Vec<DeviceEntry> {
        let mut order: Vec<(&DeviceRowKey, &String, &DeviceBucket)> = self
            .buckets
            .iter()
            .filter_map(|(id, bucket)| bucket.rows.last().map(|newest| (newest, id, bucket)))
            .collect();
        order.sort_by(|a, b| b.0.cmp(a.0));
        order
            .into_iter()
            .map(|(_, id, bucket)| {
                let distinct = bucket.platforms.iter().filter(|&&n| n > 0).count();
                let platform = if distinct == 1 {
                    ["android", "ios", "mac"][bucket
                        .platforms
                        .iter()
                        .position(|&n| n > 0)
                        .unwrap_or_default()]
                    .to_string()
                } else {
                    "generic".to_string()
                };
                DeviceEntry {
                    id: id.clone(),
                    platform,
                    name: bucket.named.last_key_value().map(|(_, name)| name.clone()),
                }
            })
            .collect()
    }

    /// Earliest start time of any row of `id` (non-finite counted as 0).
    pub(crate) fn first_seen(&self, id: &str) -> Option<f64> {
        self.buckets
            .get(id)
            .and_then(|b| b.times.first_key_value())
            .map(|(at, _)| at.0)
    }

    /// [`stable_device_order`] answered from the running summary.
    pub(crate) fn stable_order(&self, previous: &[String]) -> (Vec<String>, Vec<DeviceEntry>) {
        order_devices(self.devices(), previous, |id| {
            self.first_seen(id).unwrap_or(0.0)
        })
    }
}

/// `stableDeviceOrder`: known devices keep their slot; new ones append by first request time.
pub fn stable_device_order<R: Borrow<StateRow>>(
    devices: Vec<DeviceEntry>,
    previous: &[String],
    rows: &[R],
) -> (Vec<String>, Vec<DeviceEntry>) {
    let known: HashSet<&str> = previous.iter().map(String::as_str).collect();
    let mut first_seen: HashMap<&str, f64> = HashMap::new();
    for row in rows {
        let row = row.borrow();
        let id = row_device_id(row);
        if id.is_empty() || known.contains(id) {
            continue;
        }
        let at = if row.started_at.is_finite() {
            row.started_at
        } else {
            0.0
        };
        first_seen
            .entry(id)
            .and_modify(|v| *v = v.min(at))
            .or_insert(at);
    }
    order_devices(devices, previous, |id| {
        first_seen.get(id).copied().unwrap_or(0.0)
    })
}

/// [`stable_device_order`] given each device's first request time instead of the rows.
fn order_devices(
    devices: Vec<DeviceEntry>,
    previous: &[String],
    first_seen: impl Fn(&str) -> f64,
) -> (Vec<String>, Vec<DeviceEntry>) {
    let known: HashSet<&str> = previous.iter().map(String::as_str).collect();
    let mut added: Vec<String> = devices
        .iter()
        .map(|d| d.id.clone())
        .filter(|id| !known.contains(id.as_str()))
        .collect();
    added.reverse();
    added.sort_by(|a, b| first_seen(a).total_cmp(&first_seen(b)));
    let mut order: Vec<String> = previous.to_vec();
    order.extend(added);
    if order.len() > 512 {
        order.drain(..order.len() - 512);
    }
    let position: HashMap<&String, usize> =
        order.iter().enumerate().map(|(i, id)| (id, i)).collect();
    let mut sorted = devices;
    sorted.sort_by_key(|d| position.get(&d.id).copied().unwrap_or(usize::MAX));
    (order, sorted)
}

// ---------------------------------------------------------------------------
// Snapshot diffing
// ---------------------------------------------------------------------------

/// How a new snapshot's rows relate to the previous snapshot's rows.
#[derive(Debug, Default)]
pub(crate) struct RowDiff {
    /// For each new row, the index of the same-id row in the previous snapshot.
    pub prev: Vec<Option<usize>>,
    /// `same[i]`: new row `i` exists before and is field-for-field equal.
    pub same: Vec<bool>,
    /// Previous-snapshot indices whose ids are gone.
    pub removed: Vec<usize>,
    /// New rows with no predecessor.
    pub added: usize,
    /// Rows present in both snapshots whose content differs.
    pub changed: usize,
    /// Same ids at the same indices (nothing added, removed or moved).
    pub identity: bool,
    /// A row's grouping fields changed (device, application, kind, pin, SSE, host/url).
    pub regroup: bool,
    /// `(old index, new index)` of rows whose domain-tree contribution changed.
    pub regroup_rows: Vec<(usize, usize)>,
    /// `(old index, new index)` of rows whose device summary inputs changed.
    pub device_rows: Vec<(usize, usize)>,
    /// The new rows are strictly newest first (engine order).
    pub sorted: bool,
}

impl RowDiff {
    /// Every row is unchanged and in place.
    pub fn identical(&self) -> bool {
        self.added == 0 && self.changed == 0 && self.identity
    }
}

fn grouping_fields_differ(a: &StateRow, b: &StateRow) -> bool {
    a.device != b.device
        || a.device_id != b.device_id
        || a.device_name != b.device_name
        || a.device_platform != b.device_platform
        || a.application != b.application
        || a.client_is_local != b.client_is_local
        || is_sse(a) != is_sse(b)
        || a.started_at != b.started_at
        || a.kind != b.kind
        || a.pinned != b.pinned
        || a.saved != b.saved
}

/// Diff `new` against `old` (both newest first). Rows normally arrive by prepending and retention
/// trims the tail or the middle (limited and inspected captures evict independently), so the two
/// lists are merged by the engine's row order: a row present in both is matched at the heads with
/// a pointer/id check and no hashing. Only the leftovers, rows that exist on one side only or
/// moved, are matched by id through a small index, so the result equals a full id match.
pub(crate) fn diff_rows(old: &[Arc<StateRow>], new: &[Arc<StateRow>]) -> RowDiff {
    let mut diff = RowDiff {
        prev: vec![None; new.len()],
        same: vec![false; new.len()],
        ..RowDiff::default()
    };
    let mut unmatched_new: Vec<usize> = Vec::new();
    let mut unmatched_old: Vec<usize> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < new.len() && j < old.len() {
        let (n, o) = (&new[i], &old[j]);
        if Arc::ptr_eq(n, o) || n.id == o.id {
            diff.prev[i] = Some(j);
            i += 1;
            j += 1;
        } else if row_order(n, o) == std::cmp::Ordering::Greater {
            // `o` sorts before `n` and did not match: gone, or moved elsewhere.
            unmatched_old.push(j);
            j += 1;
        } else {
            unmatched_new.push(i);
            i += 1;
        }
    }
    unmatched_new.extend(i..new.len());
    unmatched_old.extend(j..old.len());

    if !unmatched_new.is_empty() && !unmatched_old.is_empty() {
        let index: HashMap<&str, usize> = unmatched_old
            .iter()
            .map(|&ix| (old[ix].id.as_str(), ix))
            .collect();
        let mut matched: HashSet<usize> = HashSet::new();
        for &ni in &unmatched_new {
            if let Some(&oj) = index.get(new[ni].id.as_str()) {
                diff.prev[ni] = Some(oj);
                matched.insert(oj);
            }
        }
        unmatched_old.retain(|ix| !matched.contains(ix));
    }
    diff.removed = unmatched_old;
    diff.sorted = rows_newest_first(new);
    diff.identity = diff.removed.is_empty()
        && diff
            .prev
            .iter()
            .enumerate()
            .all(|(i, prev)| *prev == Some(i));
    for (i, prev) in diff.prev.iter().enumerate() {
        match prev {
            None => diff.added += 1,
            Some(j) if Arc::ptr_eq(&old[*j], &new[i]) || old[*j] == new[i] => diff.same[i] = true,
            Some(j) => {
                diff.changed += 1;
                if DomainAgg::contribution_differs(&old[*j], &new[i]) {
                    diff.regroup = true;
                    diff.regroup_rows.push((*j, i));
                } else if grouping_fields_differ(&old[*j], &new[i]) {
                    diff.regroup = true;
                }
                if device_fields_differ(&old[*j], &new[i]) {
                    diff.device_rows.push((*j, i));
                }
            }
        }
    }
    diff
}

fn device_fields_differ(a: &StateRow, b: &StateRow) -> bool {
    a.device != b.device
        || a.device_id != b.device_id
        || a.device_name != b.device_name
        || a.device_platform != b.device_platform
        || a.started_at.to_bits() != b.started_at.to_bits()
}

/// New shared rows for `new`: unchanged rows reuse the previous `Rc`, the rest are cloned once.
fn build_row_rcs(
    old_rcs: &[Rc<StateRow>],
    old: &[Arc<StateRow>],
    new: &[Arc<StateRow>],
    diff: &RowDiff,
) -> Vec<Rc<StateRow>> {
    let reusable = old_rcs.len() == old.len();
    new.iter()
        .enumerate()
        .map(|(i, row)| match diff.prev[i] {
            Some(j) if reusable && diff.same[i] => Rc::clone(&old_rcs[j]),
            _ => Rc::new((**row).clone()),
        })
        .collect()
}

fn arc_eq<T: PartialEq>(a: &Arc<T>, b: &Arc<T>) -> bool {
    Arc::ptr_eq(a, b) || a == b
}

/// Every snapshot field except the rows is equal. Destructures exhaustively so a new field must be
/// handled here.
fn non_row_fields_equal(a: &EngineSnapshot, b: &EngineSnapshot) -> bool {
    let EngineSnapshot {
        revision,
        instance,
        settings,
        records: _,
        app_icons,
        lan_requests,
        lan_device_ttl_seconds,
        lan_addresses,
        rules,
        rules_revision,
        folders,
        traffic_tools,
        traffic_tools_revision,
        pending,
        productivity,
        scenarios,
        saved_filters,
    } = a;
    *revision == b.revision
        && *instance == b.instance
        && arc_eq(settings, &b.settings)
        && arc_eq(app_icons, &b.app_icons)
        && *lan_requests == b.lan_requests
        && *lan_device_ttl_seconds == b.lan_device_ttl_seconds
        && *lan_addresses == b.lan_addresses
        && arc_eq(rules, &b.rules)
        && *rules_revision == b.rules_revision
        && arc_eq(folders, &b.folders)
        && arc_eq(traffic_tools, &b.traffic_tools)
        && *traffic_tools_revision == b.traffic_tools_revision
        && *pending == b.pending
        && *productivity == b.productivity
        && arc_eq(scenarios, &b.scenarios)
        && arc_eq(saved_filters, &b.saved_filters)
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavKey {
    Up,
    Down,
    Home,
    End,
}

/// `moveId`.
pub fn move_id(ordered: &[String], current: Option<&str>, key: NavKey) -> Option<String> {
    if ordered.is_empty() {
        return None;
    }
    match key {
        NavKey::Home => return ordered.first().cloned(),
        NavKey::End => return ordered.last().cloned(),
        _ => {}
    }
    let index = current.and_then(|c| ordered.iter().position(|id| id == c));
    let Some(index) = index else {
        return if key == NavKey::Up {
            ordered.last().cloned()
        } else {
            ordered.first().cloned()
        };
    };
    let next = if key == NavKey::Up {
        index.saturating_sub(1)
    } else {
        (index + 1).min(ordered.len() - 1)
    };
    ordered.get(next).cloned()
}

/// `rangeIds`.
pub fn range_ids(ordered: &[String], anchor: Option<&str>, target: &str) -> HashSet<String> {
    let Some(to) = ordered.iter().position(|id| id == target) else {
        return HashSet::new();
    };
    let Some(from) = anchor.and_then(|a| ordered.iter().position(|id| id == a)) else {
        return HashSet::from([target.to_string()]);
    };
    ordered[from.min(to)..=from.max(to)]
        .iter()
        .cloned()
        .collect()
}

/// ID-based traffic table selection. `focused_id` is the primary row the inspector shows;
/// `selected_ids` is the multi-selection (bulk actions appear at ≥2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableSelection {
    pub selected_ids: HashSet<String>,
    pub anchor_id: Option<String>,
    pub focused_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionInput {
    /// Mouse click: plain selects one, shift selects range from anchor, cmd/ctrl toggles.
    Click {
        id: String,
        shift: bool,
        toggle: bool,
    },
    /// ↑ ↓ Home End; `extend` = Shift+↑/↓ range from the anchor.
    Key { key: NavKey, extend: bool },
    /// ⌘A over visible rows.
    SelectAll,
    /// "Clear selection" (keeps the focused row).
    ClearMulti,
    /// Select exactly one row (context menu target, Enter/Space, programmatic).
    Only(String),
    /// Deselect everything.
    None,
}

impl TableSelection {
    pub fn is_selected(&self, id: &str) -> bool {
        self.focused_id.as_deref() == Some(id)
            || (self.selected_ids.len() >= 2 && self.selected_ids.contains(id))
    }

    /// Bulk targets (the multi set when ≥2, else the focused row).
    pub fn targets(&self, visible: &[String]) -> Vec<String> {
        if self.selected_ids.len() >= 2 {
            visible
                .iter()
                .filter(|id| self.selected_ids.contains(*id))
                .cloned()
                .collect()
        } else {
            self.focused_id
                .iter()
                .filter(|id| visible.contains(id))
                .cloned()
                .collect()
        }
    }

    pub fn bulk_count(&self) -> usize {
        if self.selected_ids.len() >= 2 {
            self.selected_ids.len()
        } else {
            0
        }
    }

    fn only(&mut self, id: String) {
        self.anchor_id = Some(id.clone());
        self.selected_ids = HashSet::from([id.clone()]);
        self.focused_id = Some(id);
    }

    /// Apply an input against the visible row order; returns whether anything changed.
    pub fn apply(&mut self, ordered: &[String], input: SelectionInput) -> bool {
        let before = self.clone();
        match input {
            SelectionInput::Click { id, shift, toggle } => {
                if shift && self.anchor_id.is_some() {
                    self.selected_ids = range_ids(ordered, self.anchor_id.as_deref(), &id);
                    self.focused_id = Some(id);
                } else if toggle {
                    if !self.selected_ids.remove(&id) {
                        self.selected_ids.insert(id.clone());
                    }
                    self.anchor_id = Some(id.clone());
                    self.focused_id = if self.selected_ids.contains(&id) {
                        Some(id)
                    } else {
                        ordered
                            .iter()
                            .rev()
                            .find(|o| self.selected_ids.contains(*o))
                            .cloned()
                            .or(Some(id))
                    };
                } else {
                    self.only(id);
                }
            }
            SelectionInput::Key { key, extend } => {
                let Some(target) = move_id(ordered, self.focused_id.as_deref(), key) else {
                    return false;
                };
                if extend && matches!(key, NavKey::Up | NavKey::Down) {
                    let from = self
                        .anchor_id
                        .clone()
                        .or_else(|| self.focused_id.clone())
                        .unwrap_or_else(|| target.clone());
                    self.selected_ids = range_ids(ordered, Some(&from), &target);
                    if self.selected_ids.is_empty() {
                        self.selected_ids.insert(target.clone());
                    }
                    self.focused_id = Some(target);
                } else {
                    self.only(target);
                }
            }
            SelectionInput::SelectAll => {
                if ordered.is_empty() {
                    return false;
                }
                self.selected_ids = ordered.iter().cloned().collect();
                if !self
                    .focused_id
                    .as_ref()
                    .is_some_and(|f| ordered.contains(f))
                {
                    self.focused_id = ordered.first().cloned();
                }
                if self.anchor_id.is_none() {
                    self.anchor_id = ordered.first().cloned();
                }
            }
            SelectionInput::ClearMulti => {
                self.selected_ids = self.focused_id.iter().cloned().collect();
            }
            SelectionInput::Only(id) => self.only(id),
            SelectionInput::None => *self = Self::default(),
        }
        *self != before
    }

    /// `pruneIds` for ids that disappeared from the engine.
    /// Drop selection state for ids that `gone` reports as removed.
    pub fn prune_gone(&mut self, gone: impl Fn(&str) -> bool) {
        if self.selected_ids.is_empty() && self.anchor_id.is_none() && self.focused_id.is_none() {
            return;
        }
        self.selected_ids.retain(|id| !gone(id));
        if self.anchor_id.as_deref().is_some_and(&gone) {
            self.anchor_id = None;
        }
        if self.focused_id.as_deref().is_some_and(&gone) {
            self.focused_id = None;
        }
    }

    pub fn prune(&mut self, valid: &HashSet<String>) {
        self.selected_ids.retain(|id| valid.contains(id));
        if self.anchor_id.as_ref().is_some_and(|a| !valid.contains(a)) {
            self.anchor_id = None;
        }
        if self.focused_id.as_ref().is_some_and(|f| !valid.contains(f)) {
            self.focused_id = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Undo-delete, toasts, overlays
// ---------------------------------------------------------------------------

/// Rows hidden while their delete toast is visible; the engine delete runs on commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDelete {
    pub tick: u64,
    pub ids: Vec<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastEntry {
    pub id: u64,
    pub toast: Toast,
    pub shown_at: Instant,
    /// Held while hovered or focused.
    pub held: bool,
    /// Pending delete tick this toast's "Undo" belongs to.
    pub delete_tick: Option<u64>,
}

/// Which modal/overlay owns the main window right now (blocks table shortcuts and menus).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ActiveOverlay {
    #[default]
    None,
    CommandPalette,
    ShortcutSheet,
    Onboarding,
    Walkthrough,
    Confirm {
        id: String,
    },
    CustomizeDevice {
        device_id: String,
    },
    ColumnMenu,
    RowContextMenu {
        record_id: String,
    },
    DomainMenu {
        host: String,
    },
}

impl ActiveOverlay {
    pub fn is_modal(&self) -> bool {
        !matches!(self, Self::None)
    }

    /// Overlays rendered by [`crate::overlays::OverlayHost`] that support exit motion.
    pub fn is_host_overlay(&self) -> bool {
        matches!(
            self,
            Self::CommandPalette
                | Self::ShortcutSheet
                | Self::Onboarding
                | Self::Walkthrough
                | Self::Confirm { .. }
        )
    }
}

/// Snapshot of a confirm dialog kept alive while its exit animation plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingConfirm {
    pub id: String,
    pub title: String,
    pub message: Option<String>,
    pub confirm_label: String,
    pub cancel_label: String,
    pub danger: bool,
}

/// Overlay kept mounted only while its exit animation plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingOverlay {
    pub overlay: ActiveOverlay,
    /// Monotonic generation so an earlier close timer cannot clear a newer close/open.
    pub generation: u64,
    /// Snapshot for [`ActiveOverlay::Confirm`], whose entry is popped immediately on resolve.
    pub confirm: Option<ClosingConfirm>,
}

/// Security prompt variant kept mounted while its exit animation plays.
#[derive(Debug, Clone, PartialEq)]
pub enum ClosingSecurityPromptKind {
    Approval(ApprovalRequest),
    Lan {
        request: LanPendingRequest,
        device_name: Option<String>,
        waiting: usize,
        expiry: bool,
    },
}

/// Security prompt kept mounted only while its exit animation plays.
#[derive(Debug, Clone, PartialEq)]
pub struct ClosingSecurityPrompt {
    pub kind: ClosingSecurityPromptKind,
    pub generation: u64,
}

/// Toast entry kept mounted only while its exit animation plays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingToast {
    pub entry: ToastEntry,
    pub generation: u64,
}

/// Inspector tabs (5 only; tunnels show Overview only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InspectorTab {
    #[default]
    Overview,
    Request,
    Response,
    Events,
    Console,
}

impl InspectorTab {
    pub const ALL: [InspectorTab; 5] = [
        Self::Overview,
        Self::Request,
        Self::Response,
        Self::Events,
        Self::Console,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Request => "Request",
            Self::Response => "Response",
            Self::Events => "Events",
            Self::Console => "Console",
        }
    }
    pub fn menu_id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Request => "request",
            Self::Response => "response",
            Self::Events => "events",
            Self::Console => "console",
        }
    }
}

// ---------------------------------------------------------------------------
// Window registry
// ---------------------------------------------------------------------------

/// Identity of a top-level window. Rule windows are keyed by the record they were opened
/// from (`breakpoints:<recordId>`), detached inspectors by record, others are singletons.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WindowKey {
    Main,
    Breakpoints { record_id: Option<String> },
    Scripts { record_id: Option<String> },
    Paused,
    Tools,
    Settings,
    ConnectDevice,
    About,
    DetachedInspector { record_id: String },
}

impl WindowKey {
    pub fn kind(&self) -> WindowKind {
        match self {
            Self::Main => WindowKind::Main,
            Self::Breakpoints { .. } => WindowKind::Breakpoints,
            Self::Scripts { .. } => WindowKind::Scripts,
            Self::Paused => WindowKind::Paused,
            Self::Tools => WindowKind::Tools,
            Self::Settings => WindowKind::Settings,
            Self::ConnectDevice => WindowKind::ConnectDevice,
            Self::About => WindowKind::About,
            Self::DetachedInspector { .. } => WindowKind::DetachedInspector,
        }
    }

    pub fn from_route(route: &UtilityWindowRoute) -> Self {
        match route {
            UtilityWindowRoute::Breakpoints { record_id } => Self::Breakpoints {
                record_id: record_id.clone(),
            },
            UtilityWindowRoute::Scripts { record_id } => Self::Scripts {
                record_id: record_id.clone(),
            },
            UtilityWindowRoute::Paused { .. } => Self::Paused,
            UtilityWindowRoute::Tools { .. } => Self::Tools,
            UtilityWindowRoute::Settings { .. } => Self::Settings,
            UtilityWindowRoute::ConnectDevice { .. } => Self::ConnectDevice,
            UtilityWindowRoute::About => Self::About,
            UtilityWindowRoute::DetachedInspector { record_id } => Self::DetachedInspector {
                record_id: record_id.clone(),
            },
        }
    }
}

/// What the window layer should do for a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowOpenDecision<H> {
    /// Create a new window; `focus = false` means show it without activating it.
    OpenNew { focus: bool },
    /// Route into the existing window; activate it only when `focus`.
    Existing { handle: H, focus: bool },
    /// The 8-window cap is reached ("Close a window before opening another").
    LimitReached,
    /// An automatic open that should be dropped silently (cap reached).
    Ignore,
}

/// Registry of open windows, enforcing singletons and the 8-window cap.
#[derive(Debug, Clone)]
pub struct WindowRegistry<H: Copy + PartialEq = AnyWindowHandle> {
    windows: Vec<(WindowKey, H)>,
    /// Gate tokens already auto-opened (dismissed gates stay dismissed).
    opened_gates: HashSet<String>,
}

impl<H: Copy + PartialEq> Default for WindowRegistry<H> {
    fn default() -> Self {
        Self {
            windows: Vec::new(),
            opened_gates: HashSet::new(),
        }
    }
}

impl<H: Copy + PartialEq> WindowRegistry<H> {
    pub fn decide(&self, route: &UtilityWindowRoute) -> WindowOpenDecision<H> {
        let key = WindowKey::from_route(route);
        let automatic = matches!(
            route,
            UtilityWindowRoute::Paused {
                automatic: true,
                ..
            }
        );
        // Breakpoint arrivals also take focus: the held request is waiting on the user.
        if let Some(handle) = self.handle(&key) {
            return WindowOpenDecision::Existing {
                handle,
                focus: true,
            };
        }
        if self.windows.len() >= MAX_OPEN_WINDOWS {
            return if automatic {
                WindowOpenDecision::Ignore
            } else {
                WindowOpenDecision::LimitReached
            };
        }
        WindowOpenDecision::OpenNew { focus: true }
    }

    pub fn register(&mut self, key: WindowKey, handle: H) {
        self.windows.retain(|(k, _)| *k != key);
        self.windows.push((key, handle));
    }

    /// Forget a window as soon as it starts closing.
    pub fn unregister(&mut self, handle: H) -> Option<WindowKey> {
        let at = self.windows.iter().position(|(_, h)| *h == handle)?;
        Some(self.windows.remove(at).0)
    }

    pub fn handle(&self, key: &WindowKey) -> Option<H> {
        self.windows.iter().find(|(k, _)| k == key).map(|(_, h)| *h)
    }

    pub fn key_of(&self, handle: H) -> Option<&WindowKey> {
        self.windows
            .iter()
            .find(|(_, h)| *h == handle)
            .map(|(k, _)| k)
    }

    pub fn is_open(&self, kind: WindowKind) -> bool {
        self.windows.iter().any(|(k, _)| k.kind() == kind)
    }

    pub fn count(&self) -> usize {
        self.windows.len()
    }

    pub fn keys(&self) -> impl Iterator<Item = &WindowKey> {
        self.windows.iter().map(|(k, _)| k)
    }

    /// `pollPendingEditors`: returns the first new gate token that should auto-open the
    /// Breakpoints window *without stealing focus*. Gates resolved elsewhere are forgotten;
    /// nothing opens while capture is paused.
    pub fn sync_pending_gates(
        &mut self,
        pending: &[PendingGate],
        capture_paused: bool,
    ) -> Option<String> {
        let active: HashSet<&str> = if capture_paused {
            HashSet::new()
        } else {
            pending.iter().map(|g| g.token.as_str()).collect()
        };
        self.opened_gates.retain(|t| active.contains(t.as_str()));
        let mut first_new = None;
        if !capture_paused {
            for gate in pending {
                if self.opened_gates.insert(gate.token.clone()) && first_new.is_none() {
                    first_new = Some(gate.token.clone());
                }
            }
        }
        first_new
    }
}

// ---------------------------------------------------------------------------
// Column configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnConfig {
    pub id: ColumnId,
    pub label: &'static str,
    /// Resolved width in px.
    pub width: f32,
    /// Width the user dragged (persisted), if any.
    pub user_width: Option<u32>,
    pub sort: Option<SortDirection>,
}

// ---------------------------------------------------------------------------
// Status helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStatus {
    Recording,
    Paused,
    Stopped,
    Disconnected,
}

impl CaptureStatus {
    /// Toolbar state button label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Recording => "Recording",
            Self::Paused => "Paused",
            Self::Stopped => "Stopped",
            Self::Disconnected => "Disconnected",
        }
    }
    /// Footer status text.
    pub fn footer_label(self) -> &'static str {
        match self {
            Self::Recording => "Recording",
            Self::Paused => "Paused · rules bypassed",
            Self::Stopped => "Proxy stopped",
            Self::Disconnected => "Disconnected",
        }
    }
    /// Capture button label: Start (stopped), Pause (recording), Resume (paused).
    pub fn capture_button_label(self) -> &'static str {
        match self {
            Self::Recording => "Pause",
            Self::Paused => "Resume",
            _ => "Start",
        }
    }
    pub fn capture_button_aria(self) -> &'static str {
        match self {
            Self::Recording => "Pause capture and rules",
            Self::Paused => "Resume capture and rules",
            _ => "Start capture and rules",
        }
    }
}

/// Footer `active-tools` chip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActiveToolChip {
    CustomFields(usize),
    Assertions(usize),
    RepeatingRequests,
    Scenarios,
    SslInspection(usize),
    MacCapture,
    Suspended,
    Breakpoints,
    Scripts,
    MapLocal(usize),
    NetworkConditioning,
}

impl ActiveToolChip {
    pub fn label(&self) -> String {
        match self {
            Self::CustomFields(n) => format!("Custom fields · {n}"),
            Self::Assertions(n) => format!("Assertions · {n}"),
            Self::RepeatingRequests => "Repeating requests".into(),
            Self::Scenarios => "Scenarios".into(),
            Self::SslInspection(n) => format!("SSL inspection · {n}"),
            Self::MacCapture => "Mac capture".into(),
            Self::Suspended => "Suspended".into(),
            Self::Breakpoints => "Breakpoints".into(),
            Self::Scripts => "Scripts".into(),
            Self::MapLocal(n) => format!("Map Local · {n}"),
            Self::NetworkConditioning => "Network conditioning".into(),
        }
    }
}

/// Inspector layout after the responsive rule (≤860px forces Below).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InspectorLayout {
    pub position: InspectorPosition,
    pub hidden: bool,
    pub right_disabled: bool,
    pub width: f32,
    pub height: f32,
}

// ---------------------------------------------------------------------------
// Store events
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum StoreEvent {
    /// Any change; views re-render.
    Changed,
    /// A utility window should open or be routed.
    RouteRequested(UtilityWindowRoute),
    /// The detail for this record should be (re)fetched by the inspector.
    RecordInvalidated(String),
    /// The menu bar should be rebuilt.
    MenuStateChanged,
    /// Preferences were written (or failed to write) to disk.
    PreferencesSaved(Result<(), String>),
}

// ---------------------------------------------------------------------------
// AppStore
// ---------------------------------------------------------------------------

/// Inputs of the grouping caches (id index, counts, applications, devices, domain tree). Row value
/// edits that leave every grouping field alone keep this key, so those caches survive them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GroupKey {
    grouping_version: u64,
    len: usize,
    icons_len: usize,
    device_order_len: usize,
    device_order_ptr: usize,
}

/// Inputs of the filtered/sorted row caches: everything in [`GroupKey`] plus any row value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SnapshotKey {
    group: GroupKey,
    records_version: u64,
    ptr: usize,
    first_rev: u64,
    last_rev: u64,
}

#[derive(Debug)]
struct SnapshotDerived {
    key: GroupKey,
    id_to_index: HashMap<String, usize>,
    library_counts: (usize, usize, usize, usize),
    applications: Rc<Vec<ApplicationEntry>>,
    app_names: HashMap<String, String>,
    devices: Rc<Vec<DeviceEntry>>,
    device_engine_names: HashMap<String, String>,
    device_ids_present: HashSet<String>,
}

#[derive(Debug)]
struct DomainTreeDerived {
    group_key: GroupKey,
    hidden_domains: Vec<String>,
    full_tree: Rc<Vec<DomainNode>>,
    filtered_query: String,
    filtered_tree: Rc<Vec<DomainNode>>,
}

#[derive(Debug, Clone)]
struct FilteredKey {
    snapshot_key: SnapshotKey,
    hidden_domains: Vec<String>,
    pending_delete: Option<(u64, usize)>,
    library: Library,
    device: Option<String>,
    application: Option<String>,
    domain: Option<DomainFilter>,
    quick: QuickFilters,
    search_active: bool,
    search_matching_ids: Option<HashSet<String>>,
    sort: Option<SortState>,
}

#[derive(Debug)]
struct FilteredDerived {
    key: FilteredKey,
    filtered_indices: Rc<Vec<usize>>,
    sorted_indices: Rc<Vec<usize>>,
    sorted_ids: Option<Rc<Vec<String>>>,
    sorted_rows: Option<Rc<Vec<Rc<StateRow>>>>,
}

#[derive(Debug, Default)]
struct DerivedCache {
    snapshot: Option<SnapshotDerived>,
    domain_tree: Option<DomainTreeDerived>,
    filtered: Option<FilteredDerived>,
    device_apps: Option<DeviceAppsDerived>,
}

/// Attribution id prefix of apps running on an iOS simulator.
pub const IOS_SIMULATOR_APP_PREFIX: &str = "app:ios-simulator:";
/// Attribution id prefix of apps running on an Android emulator or device.
pub const ANDROID_APP_PREFIX: &str = "app:android:";
/// Prefixes of app ids that a device driver can act on, before the bundle id or package.
pub const CONTROLLED_APP_PREFIXES: [&str; 2] = [IOS_SIMULATOR_APP_PREFIX, ANDROID_APP_PREFIX];

/// One entry of the shell's device or app switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellChoice {
    pub id: String,
    pub name: String,
    pub detail: Option<String>,
}

/// "iOS 18.2 · Booted" for a driver-reported device.
fn catalog_detail(device: &DeviceSummary) -> String {
    match device.os_version.as_deref() {
        Some(os) => format!("{os} · {}", device.state.label()),
        None => device.state.label().to_string(),
    }
}

/// Per-device application request counts for the shell's app picker; built only on demand.
#[derive(Debug)]
struct DeviceAppsDerived {
    key: SnapshotKey,
    by_device: Rc<HashMap<String, HashMap<String, usize>>>,
}

/// Authoritative UI state for every window.
#[derive(Debug)]
pub struct AppStore {
    pub snapshot: EngineSnapshot,
    pub connected: bool,
    pub connection_error: Option<String>,
    pub busy: bool,
    pub action_error: Option<String>,

    pub prefs: UiPreferences,
    /// Where preferences persist; `None` in tests.
    pub prefs_dir: Option<PathBuf>,

    pub filters: TrafficFilters,
    pub sort: Option<SortState>,
    pub selection: TableSelection,
    pub inspector_tab: InspectorTab,
    /// Cached detail for `selection.focused_id` (read-only inspector).
    pub detail: Option<Arc<CaptureRecord>>,

    pub pending_delete: Option<PendingDelete>,
    pub toasts: VecDeque<ToastEntry>,
    /// Toasts currently fading out after dismissal/expiry; kept separate from `toasts` so
    /// undo/commit semantics and `toasts.len()` change detection stay untouched.
    pub closing_toasts: Vec<ClosingToast>,
    pub overlay: ActiveOverlay,
    /// Overlay currently playing its exit animation after [`AppStore::begin_closing_overlay`].
    pub closing_overlay: Option<ClosingOverlay>,
    /// Security prompt currently playing its exit animation after its decision was resolved.
    pub closing_prompt: Option<ClosingSecurityPrompt>,
    pub windows: WindowRegistry,
    /// Routes waiting for the window layer.
    pub pending_routes: VecDeque<UtilityWindowRoute>,
    /// Per-kind confirmations queued for Breakpoint / Script editor windows after an import.
    pub rule_import_notices: HashMap<RuleKind, RuleImportNotice>,
    next_rule_import_notice_id: u64,

    pub mcp_status: Option<McpStatus>,
    pub approvals: Vec<ApprovalRequest>,
    pub device_inventory: Option<DeviceInventory>,
    /// [`crate::shell::DEVICE_SHELL_ENV`] read at startup; wins over the saved toggle.
    pub device_shell_override: Option<bool>,
    /// Simulators and devices the device drivers report; `None` until first listed.
    pub device_catalog: Option<DeviceCatalog>,
    /// Installed apps per catalog device id, read while a booted device is in view.
    pub device_installed_apps: HashMap<String, Vec<DeviceApp>>,
    /// Saved screenshots and recordings per device id, newest first.
    pub device_media: HashMap<String, Vec<DeviceMedia>>,
    /// Label of the device action running per device id; one action at a time per device.
    pub device_action_running: HashMap<String, &'static str>,
    pub mac_capture_enabled: bool,
    pub update: Option<UpdateInfo>,
    /// Display names from reverse DNS (`deviceNames`).
    pub device_names: HashMap<String, String>,
    /// Stable sidebar device order.
    pub device_order: Vec<String>,
    /// Rows that arrived since the last snapshot (500ms flash).
    pub incoming_ids: HashSet<String>,
    /// A snapshot has been applied (rows seen before it are not "new").
    snapshot_applied: bool,
    toast_tick: u64,
    overlay_closing_tick: u64,
    prompt_closing_tick: u64,
    toast_closing_tick: u64,
    /// Bumped when any row value changes (filtered/sorted caches depend on it).
    records_version: u64,
    /// Bumped when row identity, order or a grouping field changes (id index, counts, apps,
    /// devices and the domain tree depend on it).
    grouping_version: u64,
    /// Shared per-row copies parallel to `snapshot.records`; unchanged rows keep their `Rc`
    /// across snapshots so the table never deep-clones the whole list.
    row_rcs: Vec<Rc<StateRow>>,
    /// Running domain-tree counts for `snapshot.records`.
    domain_agg: DomainAgg,
    /// Running device summary for `snapshot.records`; used only while its version matches
    /// `records_version`, otherwise devices are recomputed from the rows.
    device_agg: DeviceAgg,
    derived: RefCell<DerivedCache>,
}

impl Default for AppStore {
    fn default() -> Self {
        Self::new(UiPreferences::default(), None)
    }
}

impl EventEmitter<StoreEvent> for AppStore {}

/// Global handle so any window can reach the shared store entity.
#[derive(Clone)]
pub struct GlobalAppStore(pub Entity<AppStore>);

impl Global for GlobalAppStore {}

impl AppStore {
    pub fn new(prefs: UiPreferences, prefs_dir: Option<PathBuf>) -> Self {
        Self {
            snapshot: EngineSnapshot::default(),
            connected: false,
            connection_error: None,
            busy: false,
            action_error: None,
            prefs,
            prefs_dir,
            filters: TrafficFilters::default(),
            sort: None,
            selection: TableSelection::default(),
            inspector_tab: InspectorTab::default(),
            detail: None,
            pending_delete: None,
            toasts: VecDeque::new(),
            closing_toasts: Vec::new(),
            overlay: ActiveOverlay::None,
            closing_overlay: None,
            closing_prompt: None,
            windows: WindowRegistry::default(),
            pending_routes: VecDeque::new(),
            rule_import_notices: HashMap::new(),
            next_rule_import_notice_id: 0,
            mcp_status: None,
            approvals: Vec::new(),
            device_inventory: None,
            device_shell_override: None,
            device_catalog: None,
            device_installed_apps: HashMap::new(),
            device_media: HashMap::new(),
            device_action_running: HashMap::new(),
            mac_capture_enabled: false,
            update: None,
            device_names: HashMap::new(),
            device_order: Vec::new(),
            incoming_ids: HashSet::new(),
            snapshot_applied: false,
            toast_tick: 0,
            overlay_closing_tick: 0,
            prompt_closing_tick: 0,
            toast_closing_tick: 0,
            records_version: 0,
            grouping_version: 0,
            row_rcs: Vec::new(),
            domain_agg: DomainAgg::default(),
            device_agg: DeviceAgg::default(),
            derived: RefCell::new(DerivedCache::default()),
        }
    }

    /// Force invalidation of cached snapshot-derived data after an in-place row mutation.
    pub fn invalidate_records_cache(&mut self) {
        self.records_version = self.records_version.wrapping_add(1);
        self.grouping_version = self.grouping_version.wrapping_add(1);
        self.domain_agg = DomainAgg::from_rows(self.snapshot.records.iter().map(Arc::as_ref));
        self.rebuild_device_agg();
        self.row_rcs = self
            .snapshot
            .records
            .iter()
            .map(|row| Rc::new((**row).clone()))
            .collect();
    }

    /// Rebuild the device summary from `snapshot.records` (invalid when not in engine order).
    fn rebuild_device_agg(&mut self) {
        let rows = &self.snapshot.records;
        self.device_agg = if rows_newest_first(rows) {
            DeviceAgg::from_rows(rows.iter().map(Arc::as_ref), self.records_version)
        } else {
            DeviceAgg::default()
        };
    }

    /// Update pin flags for the given record IDs and invalidate derived caches if anything changed.
    pub fn set_rows_pinned(&mut self, ids: &[String], pinned: bool) {
        self.set_rows_flag(ids, pinned, |row| row.pinned, |row, v| row.pinned = v);
    }

    /// Update Saved flags for the given record IDs (optimistic, before the engine confirms).
    pub fn set_rows_saved(&mut self, ids: &[String], saved: bool) {
        self.set_rows_flag(ids, saved, |row| row.saved, |row, v| row.saved = v);
    }

    fn set_rows_flag(
        &mut self,
        ids: &[String],
        value: bool,
        get: fn(&StateRow) -> bool,
        set_flag: fn(&mut StateRow, bool),
    ) {
        let set: HashSet<&str> = ids.iter().map(String::as_str).collect();
        let indices: Vec<usize> = self
            .snapshot
            .records
            .iter()
            .enumerate()
            .filter(|(_, row)| set.contains(row.id.as_str()) && get(row) != value)
            .map(|(ix, _)| ix)
            .collect();
        if indices.is_empty() {
            return;
        }
        let rcs_in_sync = self.row_rcs.len() == self.snapshot.records.len();
        let records = Arc::make_mut(&mut self.snapshot.records);
        for ix in indices {
            let row = Arc::make_mut(&mut records[ix]);
            set_flag(row, value);
            if rcs_in_sync {
                self.row_rcs[ix] = Rc::new(row.clone());
            }
        }
        // Pin/Saved state feeds the library counts and the filter caches, not the domain tree.
        self.records_version = self.records_version.wrapping_add(1);
        self.grouping_version = self.grouping_version.wrapping_add(1);
        if !rcs_in_sync {
            self.row_rcs = self
                .snapshot
                .records
                .iter()
                .map(|row| Rc::new((**row).clone()))
                .collect();
        }
    }

    // --- engine input -----------------------------------------------------

    /// Replace the engine snapshot, tracking new rows, pruning selection and caches.
    pub fn apply_snapshot(&mut self, snapshot: EngineSnapshot) {
        self.apply_snapshot_changed(snapshot);
    }

    /// [`Self::apply_snapshot`], reporting whether anything observable changed. `false` means the
    /// snapshot equals what the store already shows and no view needs to wake.
    ///
    /// The cost is proportional to what changed: rows are diffed against the previous snapshot
    /// (skipping immediately when the shared list `Arc` or per-row `Arc`s match), unchanged rows
    /// keep their shared `Rc`, the domain tree is updated by adding/removing only the delta rows,
    /// and derived caches are invalidated only for the inputs that moved.
    pub fn apply_snapshot_changed(&mut self, mut snapshot: EngineSnapshot) -> bool {
        let was_connected = self.connected && self.connection_error.is_none();
        let same_records_arc = Arc::ptr_eq(&self.snapshot.records, &snapshot.records);
        let diff =
            (!same_records_arc).then(|| diff_rows(&self.snapshot.records, &snapshot.records));
        let rows_identical = diff.as_ref().is_none_or(RowDiff::identical);
        let others_same = non_row_fields_equal(&self.snapshot, &snapshot);
        if rows_identical && others_same && was_connected && self.snapshot_applied {
            return false;
        }

        // Keep the previous `Arc<Vec<_>>` when rows are unchanged so its address (a cache key) holds.
        let rows_unchanged_vec =
            rows_identical && self.row_rcs.len() == self.snapshot.records.len();
        let old_records = std::mem::take(&mut self.snapshot.records);
        let old_rcs = std::mem::take(&mut self.row_rcs);
        let icons_changed = !arc_eq(&self.snapshot.app_icons, &snapshot.app_icons);

        if let Some(diff) = &diff
            && !diff.removed.is_empty()
        {
            let gone: HashSet<&str> = diff
                .removed
                .iter()
                .filter_map(|&ix| old_records.get(ix))
                .map(|row| row.id.as_str())
                .collect();
            self.selection.prune_gone(|id| gone.contains(id));
            if self
                .detail
                .as_ref()
                .is_some_and(|d| gone.contains(d.id.as_str()))
            {
                self.detail = None;
            }
        }

        if rows_identical {
            self.incoming_ids.clear();
        } else if let Some(diff) = &diff {
            self.incoming_ids = if self.snapshot_applied {
                snapshot
                    .records
                    .iter()
                    .zip(&diff.prev)
                    .filter(|(_, prev)| prev.is_none())
                    .map(|(row, _)| row.id.clone())
                    .collect()
            } else {
                HashSet::new()
            };
        }
        self.snapshot_applied = true;

        if rows_unchanged_vec {
            snapshot.records = old_records;
            self.row_rcs = old_rcs;
        } else if let Some(diff) = &diff {
            self.row_rcs = build_row_rcs(&old_rcs, &old_records, &snapshot.records, diff);
            let prev_version = self.records_version;
            self.records_version = self.records_version.wrapping_add(1);
            self.update_domain_agg(&old_records, &snapshot.records, diff);
            self.update_device_agg(&old_records, &snapshot.records, diff, prev_version);
        } else {
            self.row_rcs = snapshot
                .records
                .iter()
                .map(|row| Rc::new((**row).clone()))
                .collect();
            self.records_version = self.records_version.wrapping_add(1);
            self.domain_agg = DomainAgg::from_rows(snapshot.records.iter().map(Arc::as_ref));
            self.device_agg = if rows_newest_first(&snapshot.records) {
                DeviceAgg::from_rows(
                    snapshot.records.iter().map(Arc::as_ref),
                    self.records_version,
                )
            } else {
                DeviceAgg::default()
            };
        }
        let rows_regrouped = diff
            .as_ref()
            .is_some_and(|d| !rows_identical && (d.regroup || !d.identity));
        if rows_regrouped || icons_changed {
            self.grouping_version = self.grouping_version.wrapping_add(1);
        }

        if rows_regrouped {
            let (order, _) = if self.device_agg.valid_for(self.records_version) {
                self.device_agg.stable_order(&self.device_order)
            } else {
                let devices = traffic_devices(&snapshot.records);
                stable_device_order(devices, &self.device_order, &snapshot.records)
            };
            if order != self.device_order {
                self.device_order = order;
            }
        }
        if snapshot.productivity.fields > 0 && self.prefs.apply_fields_column_first_run(true) {
            self.save_prefs();
        }
        let gate = self
            .windows
            .sync_pending_gates(&snapshot.pending, snapshot.settings.settings.capture_paused);
        if let Some(token) = gate {
            self.pending_routes.push_back(UtilityWindowRoute::Paused {
                token: Some(token),
                automatic: true,
            });
        }
        self.snapshot = snapshot;
        self.connected = true;
        self.connection_error = None;
        true
    }

    /// Bring [`Self::domain_agg`] in line with `new_rows` using the row diff.
    fn update_domain_agg(
        &mut self,
        old_rows: &[Arc<StateRow>],
        new_rows: &[Arc<StateRow>],
        diff: &RowDiff,
    ) {
        let delta = diff.added + diff.removed.len() + diff.regroup_rows.len();
        if old_rows.is_empty() || delta > new_rows.len().max(old_rows.len()) / 2 {
            self.domain_agg = DomainAgg::from_rows(new_rows.iter().map(Arc::as_ref));
            return;
        }
        for &ix in &diff.removed {
            self.domain_agg.remove(&old_rows[ix]);
        }
        for (row, prev) in new_rows.iter().zip(&diff.prev) {
            if prev.is_none() {
                self.domain_agg.add(row);
            }
        }
        for &(old_ix, new_ix) in &diff.regroup_rows {
            self.domain_agg.remove(&old_rows[old_ix]);
            self.domain_agg.add(&new_rows[new_ix]);
        }
    }

    /// Bring [`Self::device_agg`] in line with `new_rows` using the row diff. `prev_version` is the
    /// row version the summary had to match to describe `old_rows`.
    fn update_device_agg(
        &mut self,
        old_rows: &[Arc<StateRow>],
        new_rows: &[Arc<StateRow>],
        diff: &RowDiff,
        prev_version: u64,
    ) {
        if !diff.sorted {
            self.device_agg = DeviceAgg::default();
            return;
        }
        let delta = diff.added + diff.removed.len() + diff.device_rows.len();
        if !self.device_agg.valid_for(prev_version)
            || old_rows.is_empty()
            || delta > new_rows.len().max(old_rows.len()) / 2
        {
            self.device_agg =
                DeviceAgg::from_rows(new_rows.iter().map(Arc::as_ref), self.records_version);
            return;
        }
        for &ix in &diff.removed {
            self.device_agg.remove(&old_rows[ix]);
        }
        for (row, prev) in new_rows.iter().zip(&diff.prev) {
            if prev.is_none() {
                self.device_agg.add(row);
            }
        }
        for &(old_ix, new_ix) in &diff.device_rows {
            self.device_agg.remove(&old_rows[old_ix]);
            self.device_agg.add(&new_rows[new_ix]);
        }
        self.device_agg.stamp(self.records_version);
    }

    /// Fold an engine push event into the store.
    pub fn apply_event(&mut self, event: UiEvent) -> Vec<StoreEvent> {
        let mut out = vec![StoreEvent::Changed];
        match event {
            UiEvent::StateUpdated(snapshot) => {
                if !self.apply_snapshot_changed(*snapshot) {
                    // Identical to what is on screen: wake nothing.
                    return self.route_events(Vec::new());
                }
                out.push(StoreEvent::MenuStateChanged);
            }
            UiEvent::RecordUpdated { record_id, .. }
            | UiEvent::SseEventsAppended { record_id, .. } => {
                // The row itself arrives with the next `StateUpdated`, so only a record the user
                // is looking at (focused detail) or has selected needs its views to wake now.
                if self.selection.focused_id.as_deref() == Some(record_id.as_str()) {
                    out.push(StoreEvent::RecordInvalidated(record_id));
                } else if !self.selection.selected_ids.contains(&record_id) {
                    return self.route_events(Vec::new());
                }
            }
            UiEvent::PendingGatesChanged(pending) => {
                let paused = self.snapshot.settings.settings.capture_paused;
                if let Some(token) = self.windows.sync_pending_gates(&pending, paused) {
                    self.pending_routes.push_back(UtilityWindowRoute::Paused {
                        token: Some(token),
                        automatic: true,
                    });
                }
                self.snapshot.pending = pending;
            }
            UiEvent::ApprovalRequested(list) => {
                if self.approvals == list {
                    return self.route_events(Vec::new());
                }
                self.approvals = list;
            }
            UiEvent::DeviceStatusChanged(inventory) => self.device_inventory = Some(*inventory),
            UiEvent::McpStatusChanged(status) => self.mcp_status = Some(status),
            UiEvent::UpdateAvailable(update) => self.update = update,
            UiEvent::UtilityWindowRoute(route) => {
                self.pending_routes.push_back(route.clone());
                out.push(StoreEvent::RouteRequested(route));
            }
            UiEvent::Toast(toast) => {
                self.push_toast(toast, None);
            }
            UiEvent::ConnectionLost(error) => {
                self.connected = false;
                self.connection_error = Some(error);
                out.push(StoreEvent::MenuStateChanged);
            }
            UiEvent::ConnectionRestored => {
                self.connected = true;
                self.connection_error = None;
                out.push(StoreEvent::MenuStateChanged);
            }
        }
        self.route_events(out)
    }

    /// Append a `RouteRequested` for every route still queued for the window layer.
    fn route_events(&self, mut out: Vec<StoreEvent>) -> Vec<StoreEvent> {
        for route in self.pending_routes.iter() {
            let event = StoreEvent::RouteRequested(route.clone());
            if !out.contains(&event) {
                out.push(event);
            }
        }
        out
    }

    pub fn take_routes(&mut self) -> Vec<UtilityWindowRoute> {
        self.pending_routes.drain(..).collect()
    }

    /// Record per-kind counts after importing `.sgrules` / `.json` rule bundles and queue routes
    /// for destination rule windows other than `origin`.
    pub fn report_rule_import(
        &mut self,
        summary: &RuleImportSummary,
        origin: Option<RuleKind>,
    ) -> Vec<UtilityWindowRoute> {
        let mut routes = Vec::new();
        for (kind, count, route) in [
            (
                RuleKind::Breakpoints,
                summary.breakpoints,
                UtilityWindowRoute::Breakpoints { record_id: None },
            ),
            (
                RuleKind::Scripts,
                summary.scripts,
                UtilityWindowRoute::Scripts { record_id: None },
            ),
        ] {
            if count == 0 {
                continue;
            }
            self.next_rule_import_notice_id += 1;
            let id = self.next_rule_import_notice_id;
            self.rule_import_notices
                .insert(kind, RuleImportNotice { id, count });
            if origin != Some(kind) {
                self.pending_routes.push_back(route.clone());
                routes.push(route);
            }
        }
        routes
    }

    pub fn rule_import_notice(&self, kind: RuleKind) -> Option<RuleImportNotice> {
        self.rule_import_notices.get(&kind).copied()
    }

    pub fn dismiss_rule_import_notice(&mut self, kind: RuleKind, id: u64) {
        if self
            .rule_import_notices
            .get(&kind)
            .is_some_and(|n| n.id == id)
        {
            self.rule_import_notices.remove(&kind);
        }
    }

    pub fn set_record_detail(&mut self, record: Option<CaptureRecord>) {
        self.set_record_detail_arc(record.map(Arc::new));
    }

    pub fn set_record_detail_arc(&mut self, record: Option<Arc<CaptureRecord>>) {
        self.detail =
            record.filter(|r| self.selection.focused_id.as_deref() == Some(r.id.as_str()));
    }

    /// Detail for the focused row, when already fetched.
    pub fn selected_capture_detail(&self) -> Option<&CaptureRecord> {
        let focused = self.selection.focused_id.as_deref()?;
        self.detail.as_deref().filter(|d| d.id == focused)
    }

    /// Shared handle to the cached detail for the focused row, when already fetched.
    pub fn selected_capture_detail_arc(&self) -> Option<Arc<CaptureRecord>> {
        let focused = self.selection.focused_id.as_deref()?;
        self.detail.as_ref().filter(|d| d.id == focused).cloned()
    }

    /// Look up any row by ID in O(1) via the cached snapshot index.
    pub fn row_by_id(&self, id: &str) -> Option<&StateRow> {
        let ix = {
            let mut cache = self.derived.borrow_mut();
            self.ensure_snapshot_cache(&mut cache)
                .id_to_index
                .get(id)
                .copied()
        }?;
        self.snapshot
            .records
            .get(ix)
            .filter(|r| r.id == id)
            .map(Arc::as_ref)
    }

    pub fn selected_row(&self) -> Option<&StateRow> {
        let focused = self.selection.focused_id.as_deref()?;
        self.row_by_id(focused)
    }

    pub fn has_device_records(&self, id: &str) -> bool {
        let mut cache = self.derived.borrow_mut();
        self.ensure_snapshot_cache(&mut cache)
            .device_ids_present
            .contains(id)
    }

    // --- derived views ----------------------------------------------------

    fn group_key(&self) -> GroupKey {
        GroupKey {
            grouping_version: self.grouping_version,
            len: self.snapshot.records.len(),
            icons_len: self.snapshot.app_icons.len(),
            device_order_len: self.device_order.len(),
            device_order_ptr: self.device_order.as_ptr() as usize,
        }
    }

    fn snapshot_key(&self) -> SnapshotKey {
        SnapshotKey {
            group: self.group_key(),
            records_version: self.records_version,
            ptr: self.snapshot.records.as_ptr() as usize,
            first_rev: self.snapshot.records.first().map_or(0, |r| r.rev),
            last_rev: self.snapshot.records.last().map_or(0, |r| r.rev),
        }
    }

    fn ensure_snapshot_cache<'a>(&self, cache: &'a mut DerivedCache) -> &'a SnapshotDerived {
        let key = self.group_key();
        let stale = cache.snapshot.as_ref().is_none_or(|s| s.key != key);
        if stale {
            let rows = &self.snapshot.records;
            let mut id_to_index = HashMap::with_capacity(rows.len());
            let mut sse_count = 0usize;
            let mut pinned_count = 0usize;
            let mut saved_count = 0usize;
            for (ix, row) in rows.iter().enumerate() {
                id_to_index.entry(row.id.clone()).or_insert(ix);
                if is_sse(row) {
                    sse_count += 1;
                }
                if row.pinned {
                    pinned_count += 1;
                }
                if row.saved {
                    saved_count += 1;
                }
            }
            let apps = traffic_applications(rows, &self.snapshot.app_icons);
            let mut app_names = HashMap::with_capacity(apps.len());
            for app in &apps {
                app_names.insert(app.id.clone(), app.name.clone());
            }
            let (_, devices) = if self.device_agg.valid_for(self.records_version) {
                self.device_agg.stable_order(&self.device_order)
            } else {
                let raw_devices = traffic_devices(rows);
                stable_device_order(raw_devices, &self.device_order, rows)
            };
            let mut device_engine_names = HashMap::with_capacity(devices.len());
            let mut device_ids_present = HashSet::with_capacity(devices.len());
            for dev in &devices {
                device_ids_present.insert(dev.id.clone());
                if let Some(name) = &dev.name {
                    device_engine_names.insert(dev.id.clone(), name.clone());
                }
            }
            cache.snapshot = Some(SnapshotDerived {
                key,
                id_to_index,
                library_counts: (rows.len(), sse_count, pinned_count, saved_count),
                applications: Rc::new(apps),
                app_names,
                devices: Rc::new(devices),
                device_engine_names,
                device_ids_present,
            });
        }
        cache.snapshot.as_ref().unwrap()
    }

    fn ensure_domain_tree<'a>(&self, cache: &'a mut DerivedCache) -> &'a DomainTreeDerived {
        let group_key = self.group_key();
        let query = self.filters.sidebar_query.as_str();
        let full_stale = match &cache.domain_tree {
            Some(dt) => dt.group_key != group_key || dt.hidden_domains != self.prefs.hidden_domains,
            None => true,
        };
        if full_stale {
            let hidden = self.hidden_hosts();
            let full_tree = Rc::new(self.domain_agg.tree(&hidden));
            let filtered_tree = if query.trim().is_empty() {
                Rc::clone(&full_tree)
            } else {
                Rc::new(filter_host_nodes((*full_tree).clone(), query))
            };
            cache.domain_tree = Some(DomainTreeDerived {
                group_key,
                hidden_domains: self.prefs.hidden_domains.clone(),
                full_tree,
                filtered_query: query.to_string(),
                filtered_tree,
            });
        } else if let Some(dt) = &mut cache.domain_tree
            && dt.filtered_query != query
        {
            dt.filtered_tree = if query.trim().is_empty() {
                Rc::clone(&dt.full_tree)
            } else {
                Rc::new(filter_host_nodes((*dt.full_tree).clone(), query))
            };
            dt.filtered_query.clear();
            dt.filtered_query.push_str(query);
        }
        cache.domain_tree.as_ref().unwrap()
    }

    fn filtered_key_matches(&self, key: &FilteredKey, snap: SnapshotKey) -> bool {
        let search_active = self.filters.search.any_conditions();
        let pending = self.pending_delete.as_ref().map(|p| (p.tick, p.ids.len()));
        key.snapshot_key == snap
            && key.pending_delete == pending
            && key.library == self.filters.library
            && key.device == self.filters.device
            && key.application == self.filters.application
            && key.domain == self.filters.domain
            && key.quick == self.filters.quick
            && key.sort == self.sort
            && key.hidden_domains == self.prefs.hidden_domains
            && key.search_active == search_active
            && (!search_active || key.search_matching_ids == self.filters.search.matching_ids)
    }

    fn ensure_filtered<'a>(&self, cache: &'a mut DerivedCache) -> &'a mut FilteredDerived {
        let snap = self.snapshot_key();
        let hit = cache
            .filtered
            .as_ref()
            .is_some_and(|f| self.filtered_key_matches(&f.key, snap));
        if !hit {
            let hidden_hosts = self.hidden_hosts();
            let hidden_rows = self.hidden_row_ids();
            let f = &self.filters;
            let search_active = f.search.any_conditions();
            let filtered_indices: Vec<usize> = self
                .snapshot
                .records
                .iter()
                .enumerate()
                .filter(|(_, row)| {
                    !hidden_rows.contains(row.id.as_str())
                        && matches_domain(row, f.domain.as_ref())
                        && (hidden_hosts.is_empty()
                            || !hidden_hosts.contains(&record_host_segments(row).0))
                        && f.application
                            .as_ref()
                            .is_none_or(|app| record_application_id(row).as_ref() == Some(app))
                        && f.device.as_deref().is_none_or(|d| row_device_id(row) == d)
                        && matches_library(row, f.library)
                        && matches_quick_filters(row, &f.quick)
                        && (!search_active
                            || f.search
                                .matching_ids
                                .as_ref()
                                .is_some_and(|ids| ids.contains(&row.id)))
                })
                .map(|(ix, _)| ix)
                .collect();
            let filtered_rc = Rc::new(filtered_indices);
            let sorted_rc = match self.sort {
                Some(sort) => Rc::new(sort_filtered_indices(
                    &self.snapshot.records,
                    &filtered_rc,
                    sort.column,
                    sort.direction,
                )),
                None => Rc::clone(&filtered_rc),
            };
            let key = FilteredKey {
                snapshot_key: snap,
                hidden_domains: self.prefs.hidden_domains.clone(),
                pending_delete: self.pending_delete.as_ref().map(|p| (p.tick, p.ids.len())),
                library: self.filters.library,
                device: self.filters.device.clone(),
                application: self.filters.application.clone(),
                domain: self.filters.domain.clone(),
                quick: self.filters.quick.clone(),
                search_active,
                search_matching_ids: search_active
                    .then(|| self.filters.search.matching_ids.clone())
                    .flatten(),
                sort: self.sort,
            };
            cache.filtered = Some(FilteredDerived {
                key,
                filtered_indices: filtered_rc,
                sorted_indices: sorted_rc,
                sorted_ids: None,
                sorted_rows: None,
            });
        }
        cache.filtered.as_mut().unwrap()
    }

    fn hidden_hosts(&self) -> HashSet<String> {
        self.prefs.hidden_domains.iter().cloned().collect()
    }

    fn hidden_row_ids(&self) -> HashSet<&str> {
        self.pending_delete
            .as_ref()
            .map(|p| p.ids.iter().map(String::as_str).collect())
            .unwrap_or_default()
    }

    /// Number of visible filtered records without materializing or cloning rows.
    pub fn filtered_count(&self) -> usize {
        let mut cache = self.derived.borrow_mut();
        self.ensure_filtered(&mut cache).filtered_indices.len()
    }

    /// Filtered count for summary text: `None` while an initial search has not settled yet (so
    /// status strips do not flash a bogus `0` before the first search returns).
    #[must_use]
    pub fn displayed_filtered_count(&self) -> Option<usize> {
        if self.filters.search.is_initial_pending() {
            None
        } else {
            Some(self.filtered_count())
        }
    }

    /// Count of records matching every active non-search filter (used to keep the footer count
    /// stable while an initial search has not yet returned its first result).
    #[must_use]
    pub fn stable_filtered_count(&self) -> usize {
        if !self.filters.search.is_initial_pending() {
            return self.filtered_count();
        }
        let hidden_hosts = self.hidden_hosts();
        let hidden_rows = self.hidden_row_ids();
        let f = &self.filters;
        self.snapshot
            .records
            .iter()
            .filter(|row| {
                !hidden_rows.contains(row.id.as_str())
                    && matches_domain(row, f.domain.as_ref())
                    && (hidden_hosts.is_empty()
                        || !hidden_hosts.contains(&record_host_segments(row).0))
                    && f.application
                        .as_ref()
                        .is_none_or(|app| record_application_id(row).as_ref() == Some(app))
                    && f.device.as_deref().is_none_or(|d| row_device_id(row) == d)
                    && matches_library(row, f.library)
                    && matches_quick_filters(row, &f.quick)
            })
            .count()
    }

    /// `App.tsx:365`: domain, hidden hosts, application, device, library, quick filters,
    /// TLS errors and the content search; rows pending an undoable delete are hidden.
    pub fn filtered_records(&self) -> Vec<&StateRow> {
        let indices = {
            let mut cache = self.derived.borrow_mut();
            Rc::clone(&self.ensure_filtered(&mut cache).filtered_indices)
        };
        indices
            .iter()
            .filter_map(|&ix| self.snapshot.records.get(ix).map(Arc::as_ref))
            .collect()
    }

    pub fn filtered_and_sorted_records(&self) -> Vec<&StateRow> {
        let indices = {
            let mut cache = self.derived.borrow_mut();
            Rc::clone(&self.ensure_filtered(&mut cache).sorted_indices)
        };
        indices
            .iter()
            .filter_map(|&ix| self.snapshot.records.get(ix).map(Arc::as_ref))
            .collect()
    }

    pub fn sorted_ids_rc(&self) -> Rc<Vec<String>> {
        let mut cache = self.derived.borrow_mut();
        let filtered = self.ensure_filtered(&mut cache);
        if let Some(ids) = &filtered.sorted_ids {
            return Rc::clone(ids);
        }
        let ids = Rc::new(
            filtered
                .sorted_indices
                .iter()
                .filter_map(|&ix| self.snapshot.records.get(ix).map(|r| r.id.clone()))
                .collect(),
        );
        filtered.sorted_ids = Some(Rc::clone(&ids));
        ids
    }

    /// Visible rows in display order as shared handles; unchanged rows are the same `Rc` as in the
    /// previous snapshot, so building this is a pointer copy per row, never a deep clone.
    pub fn filtered_and_sorted_rows_rc(&self) -> Rc<Vec<Rc<StateRow>>> {
        let mut cache = self.derived.borrow_mut();
        let filtered = self.ensure_filtered(&mut cache);
        if let Some(rows) = &filtered.sorted_rows {
            return Rc::clone(rows);
        }
        let rows = Rc::new(
            filtered
                .sorted_indices
                .iter()
                .filter_map(|&ix| {
                    let row = self.snapshot.records.get(ix)?;
                    Some(match self.row_rcs.get(ix) {
                        Some(rc) if rc.id == row.id => Rc::clone(rc),
                        _ => Rc::new((**row).clone()),
                    })
                })
                .collect(),
        );
        filtered.sorted_rows = Some(Rc::clone(&rows));
        rows
    }

    pub fn visible_ids(&self) -> Vec<String> {
        (*self.sorted_ids_rc()).clone()
    }

    /// `hasActiveFilters` (`App.tsx:366`).
    pub fn has_active_filters(&self) -> bool {
        let f = &self.filters;
        // In the device-first shell, device and app are the window's context, not filters.
        let shell = self.device_shell_enabled();
        !self.snapshot.records.is_empty()
            && (!f.search.text.is_empty()
                || f.search
                    .conditions
                    .iter()
                    .any(|c| !c.text.trim().is_empty())
                || f.library != Library::All
                || (!shell && (f.device.is_some() || f.application.is_some()))
                || f.domain.is_some()
                || !f.quick.is_empty())
    }

    /// Parts of "Showing N of M · …" in renderer order.
    pub fn filter_summary_parts(&self) -> Vec<String> {
        let f = &self.filters;
        let mut parts = Vec::new();
        let text = f.search.text.trim();
        if !text.is_empty() {
            parts.push(format!(
                "{} {} “{}”",
                f.search.scope.label(),
                f.search.mode.label().to_lowercase(),
                text
            ));
        }
        for c in f
            .search
            .conditions
            .iter()
            .filter(|c| !c.text.trim().is_empty())
        {
            parts.push(format!(
                "{} {} {} “{}”",
                c.joiner.as_api().to_uppercase(),
                c.scope.label(),
                c.mode.label().to_lowercase(),
                c.text.trim()
            ));
        }
        if f.library != Library::All {
            parts.push(format!("Library: {}", f.library.label()));
        }
        if let Some(app) = &f.application {
            let cached_name = {
                let mut cache = self.derived.borrow_mut();
                self.ensure_snapshot_cache(&mut cache)
                    .app_names
                    .get(app)
                    .cloned()
            };
            let name = cached_name.unwrap_or_else(|| app.clone());
            parts.push(format!("App: {name}"));
        }
        if let Some(device) = &f.device {
            let name = self
                .prefs
                .device_labels
                .get(device)
                .map(|l| l.name.clone())
                .filter(|n| !n.is_empty());
            parts.push(format!(
                "Device: {}",
                name.unwrap_or_else(|| device.clone())
            ));
        }
        if let Some(domain) = &f.domain {
            parts.push(format!("Domain: {}", domain.label()));
        }
        if !f.quick.protocols.is_empty() {
            parts.push(
                f.quick
                    .protocols
                    .iter()
                    .map(|p| p.label())
                    .collect::<Vec<_>>()
                    .join(" · "),
            );
        }
        if !f.quick.content_types.is_empty() {
            parts.push(
                f.quick
                    .content_types
                    .iter()
                    .map(|t| t.label())
                    .collect::<Vec<_>>()
                    .join(" · "),
            );
        }
        if !f.quick.statuses.is_empty() {
            parts.push(
                f.quick
                    .statuses
                    .iter()
                    .map(|s| format!("{s}xx"))
                    .collect::<Vec<_>>()
                    .join(" · "),
            );
        }
        if f.quick.tls_errors_only {
            parts.push("TLS errors".into());
        }
        parts
    }

    /// "Clear all": every table filter (the sidebar query is separate and kept).
    pub fn clear_all_filters(&mut self) {
        let sidebar_query = std::mem::take(&mut self.filters.sidebar_query);
        let (device, application) = if self.device_shell_enabled() {
            (self.filters.device.take(), self.filters.application.take())
        } else {
            (None, None)
        };
        self.filters = TrafficFilters {
            sidebar_query,
            device,
            application,
            ..TrafficFilters::default()
        };
    }

    /// (all, sse, pinned, saved) sidebar counts.
    pub fn library_counts(&self) -> (usize, usize, usize, usize) {
        let mut cache = self.derived.borrow_mut();
        self.ensure_snapshot_cache(&mut cache).library_counts
    }

    /// Cached `(full_tree_empty, filtered_tree)` for the sidebar.
    pub fn cached_domain_tree(&self) -> (bool, Rc<Vec<DomainNode>>) {
        let mut cache = self.derived.borrow_mut();
        let dt = self.ensure_domain_tree(&mut cache);
        (dt.full_tree.is_empty(), Rc::clone(&dt.filtered_tree))
    }

    /// Domain tree for the sidebar (hidden hosts removed, sidebar query applied).
    pub fn domain_tree_items(&self) -> Vec<DomainNode> {
        (*self.cached_domain_tree().1).clone()
    }

    pub fn applications_rc(&self) -> Rc<Vec<ApplicationEntry>> {
        let mut cache = self.derived.borrow_mut();
        Rc::clone(&self.ensure_snapshot_cache(&mut cache).applications)
    }

    pub fn applications(&self) -> Vec<ApplicationEntry> {
        (*self.applications_rc()).clone()
    }

    /// Devices in stable sidebar order.
    pub fn devices_rc(&self) -> Rc<Vec<DeviceEntry>> {
        let mut cache = self.derived.borrow_mut();
        Rc::clone(&self.ensure_snapshot_cache(&mut cache).devices)
    }

    /// Devices in stable sidebar order.
    pub fn devices(&self) -> Vec<DeviceEntry> {
        (*self.devices_rc()).clone()
    }

    /// Label name, engine name, reverse-DNS name, `"Mac"` for loopback addresses, then the id.
    pub fn device_display_name(&self, id: &str) -> String {
        if let Some(label) = self
            .prefs
            .device_labels
            .get(id)
            .filter(|l| !l.name.is_empty())
        {
            return label.name.clone();
        }
        {
            let mut cache = self.derived.borrow_mut();
            if let Some(name) = self
                .ensure_snapshot_cache(&mut cache)
                .device_engine_names
                .get(id)
                .filter(|n| !n.is_empty() && !is_loopback_device_id(n))
            {
                return name.clone();
            }
        }
        if let Some(name) = self
            .device_names
            .get(id)
            .filter(|n| !n.is_empty() && !is_loopback_device_id(n))
        {
            return name.clone();
        }
        if is_loopback_device_id(id) {
            return "Mac".to_string();
        }
        id.to_string()
    }

    /// Resolved columns for the table (`table_width` lets the request column fill the rest).
    pub fn column_config(&self, table_width: Option<f32>) -> Vec<ColumnConfig> {
        let cols = &self.prefs.columns;
        let fixed: f32 = cols
            .iter()
            .filter(|c| **c != ColumnId::Request)
            .map(|c| {
                self.prefs
                    .column_widths
                    .get(c)
                    .copied()
                    .or(c.default_width())
                    .unwrap_or(0) as f32
            })
            .sum();
        cols.iter()
            .map(|id| {
                let user = self.prefs.column_widths.get(id).copied();
                let width = match (user, id.default_width()) {
                    (Some(w), _) => w as f32,
                    (None, Some(w)) => w as f32,
                    (None, None) => {
                        let rest = table_width
                            .map(|t| t - fixed - metrics::ACTIONS_COLUMN_WIDTH)
                            .unwrap_or(0.0);
                        rest.max(metrics::REQUEST_COLUMN_MIN)
                    }
                };
                ColumnConfig {
                    id: *id,
                    label: id.label(),
                    width,
                    user_width: user,
                    sort: self.sort.filter(|s| s.column == *id).map(|s| s.direction),
                }
            })
            .collect()
    }

    // --- mutations: selection & table -------------------------------------

    pub fn update_table_selection(&mut self, input: SelectionInput) -> bool {
        let ordered = self.sorted_ids_rc();
        let changed = self.selection.apply(&ordered, input);
        if changed && self.detail.as_ref().map(|d| &d.id) != self.selection.focused_id.as_ref() {
            self.detail = None;
            if !self.selected_row().is_some_and(|r| !is_tunnel(r)) {
                self.inspector_tab = InspectorTab::Overview;
            }
        }
        changed
    }

    /// Header click: first click ascending, then toggle (no unsorted state).
    pub fn sort_by(&mut self, column: ColumnId) {
        let direction = match self.sort {
            Some(s) if s.column == column && s.direction == SortDirection::Asc => {
                SortDirection::Desc
            }
            _ => SortDirection::Asc,
        };
        self.sort = Some(SortState { column, direction });
    }

    /// Drag or ±10 keyboard resize, clamped 48..=900.
    pub fn resize_column(&mut self, column: ColumnId, width: f64) -> u32 {
        let width = clamp_column_width(width);
        self.prefs.column_widths.insert(column, width);
        self.save_prefs();
        width
    }

    pub fn nudge_column(&mut self, column: ColumnId, delta: i32) -> u32 {
        let current = self
            .column_config(None)
            .into_iter()
            .find(|c| c.id == column)
            .map(|c| c.width as f64)
            .unwrap_or(metrics::REQUEST_COLUMN_MIN as f64);
        self.resize_column(column, current + delta as f64)
    }

    /// Double-click resets to the default width.
    pub fn reset_column(&mut self, column: ColumnId) {
        self.prefs.reset_column_width(column);
        self.save_prefs();
    }

    /// Column menu check toggle; the last visible column cannot be removed.
    pub fn toggle_column(&mut self, column: ColumnId) -> bool {
        if let Some(at) = self.prefs.columns.iter().position(|c| *c == column) {
            if self.prefs.columns.len() == 1 {
                return false;
            }
            self.prefs.columns.remove(at);
        } else {
            self.prefs.columns.push(column);
        }
        self.save_prefs();
        true
    }

    /// Drag-reorder / Alt+←/→: place `column` before or after `target`.
    pub fn move_column(&mut self, column: ColumnId, target: ColumnId, after: bool) -> bool {
        if column == target || !self.prefs.columns.contains(&target) {
            return false;
        }
        let Some(from) = self.prefs.columns.iter().position(|c| *c == column) else {
            return false;
        };
        self.prefs.columns.remove(from);
        let at = self
            .prefs
            .columns
            .iter()
            .position(|c| *c == target)
            .unwrap_or(0);
        self.prefs
            .columns
            .insert(if after { at + 1 } else { at }, column);
        self.save_prefs();
        true
    }

    pub fn move_column_by(&mut self, column: ColumnId, delta: isize) -> bool {
        let Some(at) = self.prefs.columns.iter().position(|c| *c == column) else {
            return false;
        };
        let Some(target) = at
            .checked_add_signed(delta)
            .and_then(|i| self.prefs.columns.get(i))
            .copied()
        else {
            return false;
        };
        self.move_column(column, target, delta > 0)
    }

    // --- mutations: delete with undo --------------------------------------

    /// Hide rows immediately and show "Request deleted"/"N requests deleted" with Undo.
    /// Returns ids from a previous pending delete that must now be committed to the engine.
    pub fn request_delete(&mut self, ids: Vec<String>) -> Option<Vec<String>> {
        if ids.is_empty() {
            return None;
        }
        let order = self.sorted_ids_rc();
        let gone: HashSet<&String> = ids.iter().collect();
        if let Some(focused) = self.selection.focused_id.clone()
            && gone.contains(&focused)
        {
            let index = order.iter().position(|id| *id == focused).unwrap_or(0);
            let next = order[index.min(order.len())..]
                .iter()
                .skip(1)
                .find(|id| !gone.contains(id))
                .or_else(|| order[..index].iter().rev().find(|id| !gone.contains(id)))
                .cloned();
            self.selection.focused_id = next.clone();
            self.selection.anchor_id = next;
            self.detail = None;
        }
        self.selection.selected_ids = self.selection.focused_id.iter().cloned().collect();
        let flushed = self.commit_pending_delete();
        let message = if ids.len() == 1 {
            "Request deleted".to_string()
        } else {
            format!("{} requests deleted", ids.len())
        };
        self.toast_tick += 1;
        let tick = self.toast_tick;
        self.pending_delete = Some(PendingDelete {
            tick,
            ids,
            message: message.clone(),
        });
        self.push_toast(Toast::new(message).with_action("Undo"), Some(tick));
        flushed
    }

    /// Undo: restore hidden rows; nothing is sent to the engine.
    pub fn undo_delete(&mut self) -> bool {
        let Some(pending) = self.pending_delete.take() else {
            return false;
        };
        self.drain_toasts_for_delete_tick(pending.tick);
        true
    }

    /// Commit (toast went away or another delete started): ids for `bridge.delete_records`.
    pub fn commit_pending_delete(&mut self) -> Option<Vec<String>> {
        let pending = self.pending_delete.take()?;
        self.drain_toasts_for_delete_tick(pending.tick);
        Some(pending.ids)
    }

    fn drain_toasts_for_delete_tick(&mut self, tick: u64) {
        let mut kept = VecDeque::with_capacity(self.toasts.len());
        while let Some(entry) = self.toasts.pop_front() {
            if entry.delete_tick == Some(tick) {
                self.push_closing_toast(entry);
            } else {
                kept.push_back(entry);
            }
        }
        self.toasts = kept;
    }

    // --- toasts & overlay exit motion ---------------------------------------

    fn push_closing_toast(&mut self, entry: ToastEntry) {
        self.toast_closing_tick = self.toast_closing_tick.wrapping_add(1);
        let generation = self.toast_closing_tick;
        self.closing_toasts.push(ClosingToast { entry, generation });
        const MAX_CLOSING_TOASTS: usize = 4;
        if self.closing_toasts.len() > MAX_CLOSING_TOASTS {
            let overflow = self.closing_toasts.len() - MAX_CLOSING_TOASTS;
            self.closing_toasts.drain(0..overflow);
        }
    }

    /// Removes a closing toast once its exit animation finishes. Returns `true` if removed.
    pub fn finish_closing_toast(&mut self, generation: u64) -> bool {
        let before = self.closing_toasts.len();
        self.closing_toasts.retain(|t| t.generation != generation);
        self.closing_toasts.len() != before
    }

    /// Drops all closing toasts immediately (used when reduced motion is active).
    pub fn clear_closing_toasts(&mut self) -> bool {
        if self.closing_toasts.is_empty() {
            return false;
        }
        self.closing_toasts.clear();
        true
    }

    /// Opens `overlay`, cancelling any lingering exit phase so a second open starts cleanly.
    pub fn open_overlay(&mut self, overlay: ActiveOverlay) {
        self.overlay_closing_tick = self.overlay_closing_tick.wrapping_add(1);
        self.closing_overlay = None;
        self.overlay = overlay;
    }

    /// Transitions the active host overlay into its closing phase (or clears it immediately under
    /// `reduce_motion`). Returns the closing generation when a delayed removal must be scheduled.
    pub fn begin_closing_overlay(
        &mut self,
        confirm: Option<ClosingConfirm>,
        reduce_motion: bool,
    ) -> Option<u64> {
        if !self.overlay.is_host_overlay() {
            if self.overlay != ActiveOverlay::None {
                self.overlay = ActiveOverlay::None;
            }
            return None;
        }
        let prev = std::mem::take(&mut self.overlay);
        self.overlay_closing_tick = self.overlay_closing_tick.wrapping_add(1);
        if reduce_motion {
            self.closing_overlay = None;
            return None;
        }
        let generation = self.overlay_closing_tick;
        self.closing_overlay = Some(ClosingOverlay {
            overlay: prev,
            generation,
            confirm,
        });
        Some(generation)
    }

    /// Finishes the closing overlay phase only if `generation` matches the current close.
    pub fn finish_closing_overlay(&mut self, generation: u64) -> bool {
        if self
            .closing_overlay
            .as_ref()
            .is_some_and(|c| c.generation == generation)
        {
            self.closing_overlay = None;
            true
        } else {
            false
        }
    }

    /// Transitions a resolved security prompt into its closing visual phase (or clears it under
    /// `reduce_motion`). Returns the closing generation when a timer should clear it.
    pub fn begin_closing_prompt(
        &mut self,
        kind: ClosingSecurityPromptKind,
        reduce_motion: bool,
    ) -> Option<u64> {
        self.prompt_closing_tick = self.prompt_closing_tick.wrapping_add(1);
        if reduce_motion {
            self.closing_prompt = None;
            return None;
        }
        let generation = self.prompt_closing_tick;
        self.closing_prompt = Some(ClosingSecurityPrompt { kind, generation });
        Some(generation)
    }

    /// Finishes the closing security-prompt phase only if `generation` matches the current close.
    pub fn finish_closing_prompt(&mut self, generation: u64) -> bool {
        if self
            .closing_prompt
            .as_ref()
            .is_some_and(|p| p.generation == generation)
        {
            self.closing_prompt = None;
            true
        } else {
            false
        }
    }

    /// Drops any closing security prompt immediately.
    pub fn clear_closing_prompt(&mut self) -> bool {
        if self.closing_prompt.is_none() {
            return false;
        }
        self.prompt_closing_tick = self.prompt_closing_tick.wrapping_add(1);
        self.closing_prompt = None;
        true
    }

    pub fn push_toast(&mut self, toast: Toast, delete_tick: Option<u64>) -> u64 {
        self.toast_tick += 1;
        let id = self.toast_tick;
        // The renderer shows one toast at a time; a new one replaces the old.
        if let Some(old) = self.toasts.pop_front() {
            if old.delete_tick.is_some() && delete_tick.is_none() {
                self.toasts.push_back(old);
            } else {
                self.push_closing_toast(old);
            }
        }
        self.toasts.push_back(ToastEntry {
            id,
            toast,
            shown_at: Instant::now(),
            held: false,
            delete_tick,
        });
        id
    }

    pub fn dismiss_toast(&mut self, id: u64) -> Option<Vec<String>> {
        let entry = self
            .toasts
            .iter()
            .position(|t| t.id == id)
            .and_then(|at| self.toasts.remove(at))?;
        let delete_tick = entry.delete_tick;
        self.push_closing_toast(entry);
        match (delete_tick, &self.pending_delete) {
            (Some(tick), Some(p)) if p.tick == tick => self.commit_pending_delete(),
            _ => None,
        }
    }

    /// Expire unheld toasts older than 5s; returns delete ids to commit.
    pub fn expire_toasts(&mut self, now: Instant) -> Option<Vec<String>> {
        let lifetime = Duration::from_millis(motion::TOAST_LIFETIME_MS);
        let expired: Vec<u64> = self
            .toasts
            .iter()
            .filter(|t| !t.held && now.duration_since(t.shown_at) >= lifetime)
            .map(|t| t.id)
            .collect();
        let mut commit = None;
        for id in expired {
            if let Some(ids) = self.dismiss_toast(id) {
                commit = Some(ids);
            }
        }
        commit
    }

    // --- layout & preferences -------------------------------------------------

    pub fn save_prefs(&mut self) -> Option<Result<(), String>> {
        self.prefs.sanitize();
        let dir = self.prefs_dir.as_ref()?;
        Some(save_preferences(dir, &self.prefs).map_err(|e| e.to_string()))
    }

    pub fn set_theme(&mut self, mode: ThemeMode) {
        self.prefs.theme = mode;
        self.save_prefs();
    }

    pub fn set_glass_chrome(&mut self, enabled: bool) {
        self.prefs.glass_chrome = enabled;
        self.save_prefs();
    }

    pub fn toggle_sidebar_pinned(&mut self) {
        self.prefs.sidebar_pinned = !self.prefs.sidebar_pinned;
        self.save_prefs();
    }

    pub fn set_sidebar_width(&mut self, width: f32) {
        self.prefs.sidebar_width = clamp_sidebar_width(width);
        self.save_prefs();
    }

    pub fn toggle_favorite(&mut self, kind: FavoriteKind, id: &str, name: &str) {
        self.prefs.favorites.toggle(kind, id, name);
        self.save_prefs();
    }

    /// Hide or restore a domain host (hidden hosts drop out of the table and tree).
    pub fn set_domain_hidden(&mut self, host: &str, hidden: bool) {
        self.prefs.toggle_hidden_domain(host, hidden);
        if hidden && self.filters.domain.as_ref().is_some_and(|d| d.host == host) {
            self.filters.domain = None;
        }
        self.save_prefs();
    }

    pub fn inspector_layout(&self, window_width: f32, window_height: f32) -> InspectorLayout {
        let forced = window_width <= metrics::FORCE_INSPECTOR_BELOW_MAX_WIDTH;
        InspectorLayout {
            position: if forced {
                InspectorPosition::Below
            } else {
                self.prefs.inspector_position
            },
            hidden: self.prefs.inspector_hidden,
            right_disabled: forced,
            width: clamp_inspector_width(self.prefs.inspector_width, window_width),
            height: clamp_inspector_height(self.prefs.inspector_height, window_height),
        }
    }

    /// Right/Below buttons and menu: re-choosing the active position hides the inspector.
    pub fn choose_inspector_position(&mut self, position: InspectorPosition) {
        if !self.prefs.inspector_hidden && self.prefs.inspector_position == position {
            self.prefs.inspector_hidden = true;
        } else {
            self.prefs.inspector_position = position;
            self.prefs.inspector_hidden = false;
        }
        self.save_prefs();
    }

    pub fn set_inspector_hidden(&mut self, hidden: bool) {
        self.prefs.inspector_hidden = hidden;
        self.save_prefs();
    }

    /// Splitter drag for the right inspector; below 160px hides it and keeps the stored width.
    pub fn drag_inspector_width(&mut self, width: f32, window_width: f32) {
        if width < metrics::INSPECTOR_WIDTH_HIDE_BELOW {
            self.prefs.inspector_hidden = true;
        } else {
            self.prefs.inspector_width = clamp_inspector_width(width, window_width);
            self.prefs.inspector_hidden = false;
        }
        self.save_prefs();
    }

    /// Splitter drag for the below inspector; below 90px hides it.
    pub fn drag_inspector_height(&mut self, height: f32, window_height: f32) {
        if height < metrics::INSPECTOR_HEIGHT_HIDE_BELOW {
            self.prefs.inspector_hidden = true;
        } else {
            self.prefs.inspector_height = clamp_inspector_height(height, window_height);
            self.prefs.inspector_hidden = false;
        }
        self.save_prefs();
    }

    // --- status ---------------------------------------------------------------

    pub fn capture_status(&self) -> CaptureStatus {
        if !self.connected || self.connection_error.is_some() {
            CaptureStatus::Disconnected
        } else if !self.snapshot.settings.proxy_running {
            CaptureStatus::Stopped
        } else if self.snapshot.settings.settings.capture_paused {
            CaptureStatus::Paused
        } else {
            CaptureStatus::Recording
        }
    }

    /// Toolbar address: LAN IP when listening on 0.0.0.0, empty while stopped.
    pub fn proxy_address(&self) -> String {
        let s = &self.snapshot.settings;
        if !s.proxy_running {
            return String::new();
        }
        let host = if s.settings.listen_host == "0.0.0.0" {
            self.snapshot
                .lan_addresses
                .first()
                .map(String::as_str)
                .unwrap_or("127.0.0.1")
        } else {
            "127.0.0.1"
        };
        format!("{host}:{}", s.settings.proxy_port)
    }

    /// Footer `active-tools` chips in renderer order.
    pub fn active_tool_chips(&self) -> Vec<ActiveToolChip> {
        let s = &self.snapshot;
        let mut chips = Vec::new();
        if s.productivity.fields > 0 {
            chips.push(ActiveToolChip::CustomFields(s.productivity.fields));
        }
        if s.productivity.assertions > 0 {
            chips.push(ActiveToolChip::Assertions(s.productivity.assertions));
        }
        if s.productivity.replay_running {
            chips.push(ActiveToolChip::RepeatingRequests);
        }
        if s.scenarios.iter().any(|r| r.enabled) {
            chips.push(ActiveToolChip::Scenarios);
        }
        if !s.settings.settings.tls_domains.is_empty() {
            chips.push(ActiveToolChip::SslInspection(
                s.settings.settings.tls_domains.len(),
            ));
        }
        if self.mac_capture_enabled {
            chips.push(ActiveToolChip::MacCapture);
        }
        let map_local_enabled = s
            .traffic_tools
            .map_local_rules
            .iter()
            .filter(|r| r.enabled)
            .count();
        let suspended = s.settings.settings.capture_paused || !s.settings.proxy_running;
        if suspended
            && (s.rules.iter().any(|r| r.is_enabled())
                || map_local_enabled > 0
                || s.traffic_tools.network.enabled)
        {
            chips.push(ActiveToolChip::Suspended);
        }
        if s.rules
            .iter()
            .any(|r| r.is_enabled() && r.breakpoint != Some(false))
        {
            chips.push(ActiveToolChip::Breakpoints);
        }
        if s.rules.iter().any(|r| r.is_enabled() && r.script.is_some()) {
            chips.push(ActiveToolChip::Scripts);
        }
        if map_local_enabled > 0 {
            chips.push(ActiveToolChip::MapLocal(map_local_enabled));
        }
        if s.traffic_tools.network.enabled {
            chips.push(ActiveToolChip::NetworkConditioning);
        }
        chips
    }

    /// LAN prompt is suppressed while Settings, Setup, the device editor, tour or walkthrough is open.
    pub fn lan_prompt_suppressed(&self) -> bool {
        crate::overlays::security_prompts::lan_suppressed(&self.windows, &self.overlay)
    }

    /// Update banner: available and not dismissed.
    pub fn visible_update(&self) -> Option<&UpdateInfo> {
        self.update
            .as_ref()
            .filter(|u| self.prefs.update_dismissed.as_deref() != Some(u.version.as_str()))
    }
}

// ---------------------------------------------------------------------------
// Device-first shell
// ---------------------------------------------------------------------------

impl AppStore {
    /// Whether the device-first shell is on; the environment override wins over the preference.
    #[must_use]
    pub fn device_shell_enabled(&self) -> bool {
        self.device_shell_override
            .unwrap_or(self.prefs.device_shell.enabled)
    }

    #[must_use]
    pub fn shell_device_kind(&self) -> DeviceKind {
        DeviceKind::of(self.filters.device.as_deref())
    }

    /// Platform accent for the chrome: the device in view while the device app is on.
    #[must_use]
    pub fn shell_platform(&self) -> crate::theme::Platform {
        if self.device_shell_enabled() {
            self.shell_device_kind().platform()
        } else {
            crate::theme::Platform::Neutral
        }
    }

    /// The saved section when the current device offers it, otherwise Network.
    #[must_use]
    pub fn shell_section(&self) -> ShellSection {
        self.shell_device_kind()
            .resolve(self.prefs.device_shell.section)
    }

    /// Persist the toggle. Turning the shell on keeps the device and app currently in view.
    pub fn set_device_shell_enabled(&mut self, enabled: bool) {
        self.prefs.device_shell.enabled = enabled;
        if enabled {
            self.prefs.device_shell.device = self.filters.device.clone();
            self.prefs.device_shell.app = self.filters.application.clone();
        }
        self.save_prefs();
    }

    /// Point the traffic filters at the saved device and app (used at startup).
    pub fn restore_shell_context(&mut self) {
        self.filters.device = self.prefs.device_shell.device.clone();
        self.filters.application = self.prefs.device_shell.app.clone();
        self.filters.library = Library::All;
    }

    /// Show `section` if the current device offers it. Returns whether it is now shown.
    pub fn select_shell_section(&mut self, section: ShellSection) -> bool {
        if !self.shell_device_kind().supports(section) {
            return false;
        }
        if self.prefs.device_shell.section != section {
            self.prefs.device_shell.section = section;
            self.save_prefs();
        }
        true
    }

    /// Switch the window to `device` (`None`: all devices). The app picked for another device
    /// does not carry over.
    pub fn select_shell_device(&mut self, device: Option<String>) {
        if self.filters.device != device {
            self.filters.application = None;
        }
        self.filters.device = device;
        self.filters.library = Library::All;
        self.remember_shell_context();
    }

    /// Focus the window on `app` (`None`: every app on the device).
    pub fn select_shell_app(&mut self, app: Option<String>) {
        self.filters.application = app;
        self.remember_shell_context();
    }

    fn remember_shell_context(&mut self) {
        let shell = &mut self.prefs.device_shell;
        if shell.device != self.filters.device || shell.app != self.filters.application {
            shell.device = self.filters.device.clone();
            shell.app = self.filters.application.clone();
            self.save_prefs();
        }
    }

    /// Applications seen in traffic from `device` (`None`: every device), in sidebar order with
    /// that device's request counts.
    #[must_use]
    pub fn shell_applications(&self, device: Option<&str>) -> Vec<ApplicationEntry> {
        let all = self.applications_rc();
        let Some(device) = device else {
            return (*all).clone();
        };
        let by_device = self.device_app_counts();
        let Some(counts) = by_device.get(device) else {
            return Vec::new();
        };
        all.iter()
            .filter_map(|app| {
                counts.get(&app.id).map(|&count| ApplicationEntry {
                    count,
                    ..app.clone()
                })
            })
            .collect()
    }

    /// The device in view as its driver reports it, when a driver knows it.
    #[must_use]
    pub fn shell_catalog_device(&self) -> Option<&DeviceSummary> {
        let id = self.filters.device.as_deref()?;
        self.device_catalog.as_ref()?.device(id)
    }

    /// [`Self::device_display_name`], falling back to the driver's name for a device that has
    /// sent no traffic yet.
    #[must_use]
    pub fn shell_device_name(&self, id: &str) -> String {
        let name = self.device_display_name(id);
        if name != id {
            return name;
        }
        self.device_catalog
            .as_ref()
            .and_then(|catalog| catalog.device(id))
            .map_or(name, |device| device.name.clone())
    }

    /// Devices for the switcher: those seen in traffic in sidebar order, then driver-reported
    /// devices that have sent nothing yet.
    #[must_use]
    pub fn shell_device_choices(&self) -> Vec<ShellChoice> {
        let catalog = self.device_catalog.as_ref();
        let detail = |id: &str| {
            catalog.and_then(|c| c.device(id)).map_or_else(
                || DeviceKind::of(Some(id)).label().to_string(),
                catalog_detail,
            )
        };
        let mut seen = HashSet::new();
        let mut choices: Vec<ShellChoice> = self
            .devices_rc()
            .iter()
            .map(|device| {
                seen.insert(device.id.clone());
                ShellChoice {
                    id: device.id.clone(),
                    name: self.shell_device_name(&device.id),
                    detail: Some(detail(&device.id)),
                }
            })
            .collect();
        for device in catalog.map_or(&[][..], |c| c.devices.as_slice()) {
            if seen.insert(device.id.clone()) {
                choices.push(ShellChoice {
                    id: device.id.clone(),
                    name: self.shell_device_name(&device.id),
                    detail: Some(catalog_detail(device)),
                });
            }
        }
        choices
    }

    /// Apps for the switcher: those seen in traffic with their request counts, then apps the
    /// user installed on the device that have sent nothing yet.
    #[must_use]
    pub fn shell_app_choices(&self) -> Vec<ShellChoice> {
        let device = self.filters.device.as_deref();
        let mut seen = HashSet::new();
        let mut choices: Vec<ShellChoice> = self
            .shell_applications(device)
            .into_iter()
            .map(|app| {
                seen.insert(app.id.clone());
                ShellChoice {
                    id: app.id,
                    name: app.name,
                    detail: Some(app.count.to_string()),
                }
            })
            .collect();
        let installed = device.and_then(|id| self.device_installed_apps.get(id));
        for app in installed.into_iter().flatten() {
            if app.user_installed && seen.insert(app.id.clone()) {
                choices.push(ShellChoice {
                    id: app.id.clone(),
                    name: app.name.clone(),
                    detail: Some("Installed".to_string()),
                });
            }
        }
        choices
    }

    /// Name of `app` from traffic, then from the device's installed apps, then the id.
    #[must_use]
    pub fn shell_app_name(&self, app: &str) -> String {
        if let Some(entry) = self.applications_rc().iter().find(|a| a.id == app) {
            return entry.name.clone();
        }
        self.device_installed_apps
            .values()
            .flatten()
            .find(|a| a.id == app)
            .map_or_else(|| app.to_string(), |a| a.name.clone())
    }

    /// Bundle id or package of the app in view when it runs on a device a driver controls.
    #[must_use]
    pub fn shell_app_bundle_id(&self) -> Option<&str> {
        let app = self.filters.application.as_deref()?;
        CONTROLLED_APP_PREFIXES
            .iter()
            .find_map(|prefix| app.strip_prefix(prefix))
    }

    fn device_app_counts(&self) -> Rc<HashMap<String, HashMap<String, usize>>> {
        let key = self.snapshot_key();
        let mut cache = self.derived.borrow_mut();
        if let Some(derived) = cache.device_apps.as_ref().filter(|d| d.key == key) {
            return Rc::clone(&derived.by_device);
        }
        let mut counts: HashMap<&str, HashMap<&str, usize>> = HashMap::new();
        for row in self.snapshot.records.iter() {
            if let Some(app) = application_id_ref(row) {
                *counts
                    .entry(row_device_id(row))
                    .or_default()
                    .entry(app)
                    .or_default() += 1;
            }
        }
        let by_device: HashMap<String, HashMap<String, usize>> = counts
            .into_iter()
            .map(|(device, apps)| {
                let apps = apps
                    .into_iter()
                    .map(|(app, n)| (app.to_string(), n))
                    .collect();
                (device.to_string(), apps)
            })
            .collect();
        let by_device = Rc::new(by_device);
        cache.device_apps = Some(DeviceAppsDerived {
            key,
            by_device: Rc::clone(&by_device),
        });
        by_device
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{shared_rows, synthetic_row};
    use streamglass_core::{ApplicationInfo, TlsFailureInfo};

    fn row(id: &str, method: &str, url: &str, t: f64) -> StateRow {
        synthetic_row(id, method, url, t)
    }

    fn store_with(rows: Vec<StateRow>) -> AppStore {
        let mut store = AppStore::default();
        let mut snapshot = EngineSnapshot {
            records: shared_rows(rows),
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.settings).proxy_running = true;
        store.apply_snapshot(snapshot);
        store
    }

    fn ids(rows: &[&StateRow]) -> Vec<String> {
        rows.iter().map(|r| r.id.clone()).collect()
    }

    fn sample() -> Vec<StateRow> {
        let mut sse = row("sse", "GET", "https://api.example.com/v1/stream", 5.0);
        sse.is_sse = true;
        sse.event_count = 3;
        sse.response_content_type = "text/event-stream".into();
        sse.has_json_events = true;
        let mut post = row("post", "POST", "http://example.test/login?next=%2F", 4.0);
        post.status_code = Some(404);
        post.request_content_type = "application/x-www-form-urlencoded".into();
        post.response_content_type = "text/html; charset=utf-8".into();
        post.pinned = true;
        let mut tunnel = row("tun", "CONNECT", "secure.example.org:443", 3.0);
        tunnel.kind = "tunnel".into();
        tunnel.host = Some("secure.example.org".into());
        tunnel.port = Some(443);
        tunnel.status_code = None;
        tunnel.tls_failure = Some(TlsFailureInfo {
            side: "client".into(),
            reason: "unknown ca".into(),
            at: 3.0,
            likely_cause: "cert".into(),
        });
        let mut img = row("img", "GET", "https://cdn.example.com/a/b/c.png", 2.0);
        img.response_content_type = "image/png".into();
        img.status_code = Some(500);
        img.device_id = Some("ios-simulator:ABC".into());
        img.device_name = Some("iPhone 17".into());
        img.device_platform = Some("ios".into());
        img.application = Some(ApplicationInfo {
            id: Some("com.example.app".into()),
            name: Some("Example".into()),
            ..Default::default()
        });
        vec![sse, post, tunnel, img]
    }

    #[test]
    fn url_parsing_matches_whatwg_basics() {
        let u = parse_url("HTTPS://API.Example.com:443/v1/items?x=1#frag").unwrap();
        assert_eq!(
            (u.host.as_str(), u.pathname.as_str(), u.search.as_str()),
            ("api.example.com", "/v1/items", "?x=1")
        );
        let u = parse_url("http://localhost:8080").unwrap();
        assert_eq!(
            (u.host.as_str(), u.pathname.as_str(), u.port),
            ("localhost:8080", "/", Some(8080))
        );
        assert!(parse_url("secure.example.org:443").is_none());
        assert_eq!(parse_url("http://[::1]:9090/x").unwrap().hostname, "[::1]");
    }

    #[test]
    fn row_classification() {
        let rows = sample();
        assert!(is_sse(&rows[0]));
        assert_eq!(
            record_content_types(&rows[0]),
            vec![ContentType::Json],
            "JSON SSE events upgrade 'other'"
        );
        assert_eq!(
            record_content_types(&rows[1]),
            vec![ContentType::Document, ContentType::Form]
        );
        assert!(record_content_types(&rows[2]).is_empty());
        assert_eq!(record_content_types(&rows[3]), vec![ContentType::Media]);
        assert_eq!(ssl_state(&rows[2]), SslState::Encrypted);
        assert_eq!(ssl_state(&rows[1]), SslState::Plain);
        assert_eq!(ssl_state(&rows[3]), SslState::Inspected);
        assert_eq!(status_class(&rows[1]), Some(4));
        assert_eq!(status_class(&rows[2]), None);
        assert_eq!(classify_mime("application/problem+json"), ContentType::Json);
        assert_eq!(classify_mime("text/javascript"), ContentType::Js);
        assert_eq!(classify_mime("text/event-stream"), ContentType::Other);
        assert_eq!(classify_mime("application/pdf"), ContentType::Document);
    }

    #[test]
    fn filtering_pipeline() {
        let mut store = store_with(sample());
        assert_eq!(store.filtered_records().len(), 4);
        assert!(!store.has_active_filters());

        store.filters.library = Library::Sse;
        assert_eq!(ids(&store.filtered_records()), ["sse"]);
        store.filters.library = Library::Pinned;
        assert_eq!(ids(&store.filtered_records()), ["post"]);
        store.filters.library = Library::All;

        store.filters.quick.toggle_protocol(Protocol::Https);
        assert_eq!(ids(&store.filtered_records()), ["sse", "tun", "img"]);
        store.filters.quick.toggle_status(5);
        assert_eq!(
            ids(&store.filtered_records()),
            ["img"],
            "AND across groups, tunnels have no status"
        );
        store.filters.quick = QuickFilters::default();
        store.filters.quick.toggle_protocol(Protocol::Http);
        store.filters.quick.toggle_protocol(Protocol::Sse);
        assert_eq!(
            ids(&store.filtered_records()),
            ["sse", "post"],
            "OR within protocol group"
        );
        store.filters.quick = QuickFilters {
            tls_errors_only: true,
            ..Default::default()
        };
        assert_eq!(ids(&store.filtered_records()), ["tun"]);
        store.filters.quick = QuickFilters {
            content_types: vec![ContentType::Form],
            ..Default::default()
        };
        assert_eq!(ids(&store.filtered_records()), ["post"]);
        store.filters.quick = QuickFilters::default();

        store.filters.device = Some("ios-simulator:ABC".into());
        assert_eq!(ids(&store.filtered_records()), ["img"]);
        store.filters.device = None;
        store.filters.application = Some("com.example.app".into());
        assert_eq!(ids(&store.filtered_records()), ["img"]);
        store.filters.application = Some(UNKNOWN_APPLICATION_ID.into());
        assert_eq!(
            store.filtered_records().len(),
            3,
            "local clients without attribution"
        );
        store.filters.application = None;

        store.filters.domain = Some(DomainFilter {
            host: "api.example.com".into(),
            path: Some("/v1".into()),
        });
        assert_eq!(ids(&store.filtered_records()), ["sse"]);
        store.filters.domain = None;

        store.set_domain_hidden("cdn.example.com", true);
        assert_eq!(store.filtered_records().len(), 3);
        store.set_domain_hidden("cdn.example.com", false);

        store.filters.search.text = "login".into();
        assert!(
            store.filtered_records().is_empty(),
            "search pending until ids arrive"
        );
        store.filters.search.matching_ids = Some(HashSet::from(["post".to_string()]));
        assert_eq!(ids(&store.filtered_records()), ["post"]);
        assert!(store.has_active_filters());
        assert_eq!(store.filter_summary_parts(), ["URL contains “login”"]);
        store.clear_all_filters();
        assert!(!store.has_active_filters());
    }

    #[test]
    fn displayed_and_stable_filtered_counts_avoid_initial_zero_flicker() {
        let mut store = store_with(sample());
        store.filters.quick.toggle_protocol(Protocol::Https);
        assert_eq!(store.displayed_filtered_count(), Some(3));
        assert_eq!(store.stable_filtered_count(), 3);

        // Initial search typed before engine responds: summary shows pending (None) and footer
        // keeps the pre-search filtered count (3) rather than flashing 0.
        store.filters.search.text = "sse".into();
        assert_eq!(store.displayed_filtered_count(), None);
        assert_eq!(store.stable_filtered_count(), 3);

        // Once settled with 1 match, both report 1.
        let req = store.filters.search.request();
        assert!(store.filters.search.apply_result(
            req,
            Ok(crate::bridge::SearchResponse {
                ids: vec!["sse".into()],
                warning: None,
            }),
        ));
        assert_eq!(store.displayed_filtered_count(), Some(1));
        assert_eq!(store.stable_filtered_count(), 1);

        // Editing query keeps the last settled result until the new result arrives.
        store.filters.search.text = "sse-none".into();
        assert_eq!(store.displayed_filtered_count(), Some(1));
        assert_eq!(store.stable_filtered_count(), 1);

        // Settling with 0 matches updates both to 0.
        let req2 = store.filters.search.request();
        assert!(store.filters.search.apply_result(
            req2,
            Ok(crate::bridge::SearchResponse {
                ids: Vec::new(),
                warning: None,
            }),
        ));
        assert_eq!(store.displayed_filtered_count(), Some(0));
        assert_eq!(store.stable_filtered_count(), 0);
    }

    #[test]
    fn sorting_is_stable_and_missing_values_last() {
        let mut store = store_with(sample());
        store.sort_by(ColumnId::Status);
        assert_eq!(store.sort.unwrap().direction, SortDirection::Asc);
        let sorted = ids(&store.filtered_and_sorted_records());
        assert_eq!(sorted, ["sse", "post", "img", "tun"]);
        store.sort_by(ColumnId::Status);
        assert_eq!(store.sort.unwrap().direction, SortDirection::Desc);
        assert_eq!(
            ids(&store.filtered_and_sorted_records()),
            ["img", "post", "sse", "tun"]
        );
        store.sort_by(ColumnId::Method);
        assert_eq!(
            ids(&store.filtered_and_sorted_records()),
            ["tun", "sse", "img", "post"]
        );
        store.sort_by(ColumnId::Time);
        assert_eq!(
            ids(&store.filtered_and_sorted_records()),
            ["img", "tun", "post", "sse"]
        );
    }

    #[test]
    fn id_based_range_multi_select() {
        let mut store = store_with(sample());
        let order = store.visible_ids();
        assert_eq!(order, ["sse", "post", "tun", "img"]);
        store.update_table_selection(SelectionInput::Click {
            id: "post".into(),
            shift: false,
            toggle: false,
        });
        assert_eq!(store.selection.focused_id.as_deref(), Some("post"));
        store.update_table_selection(SelectionInput::Click {
            id: "img".into(),
            shift: true,
            toggle: false,
        });
        assert_eq!(store.selection.bulk_count(), 3);
        assert!(store.selection.is_selected("tun") && !store.selection.is_selected("sse"));
        // Range survives a re-sort because it is ID based.
        store.sort_by(ColumnId::Method);
        assert!(store.selection.is_selected("post") && store.selection.is_selected("img"));
        store.sort = None;
        store.update_table_selection(SelectionInput::Click {
            id: "tun".into(),
            shift: false,
            toggle: true,
        });
        assert!(!store.selection.selected_ids.contains("tun"));
        assert_eq!(store.selection.anchor_id.as_deref(), Some("tun"));
        store.update_table_selection(SelectionInput::Only("sse".into()));
        store.update_table_selection(SelectionInput::Key {
            key: NavKey::Down,
            extend: true,
        });
        store.update_table_selection(SelectionInput::Key {
            key: NavKey::Down,
            extend: true,
        });
        assert_eq!(store.selection.selected_ids.len(), 3);
        assert_eq!(store.selection.focused_id.as_deref(), Some("tun"));
        store.update_table_selection(SelectionInput::Key {
            key: NavKey::End,
            extend: false,
        });
        assert_eq!(store.selection.focused_id.as_deref(), Some("img"));
        assert_eq!(store.selection.bulk_count(), 0);
        store.update_table_selection(SelectionInput::SelectAll);
        assert_eq!(store.selection.bulk_count(), 4);
        store.update_table_selection(SelectionInput::ClearMulti);
        assert_eq!(
            store.selection.selected_ids,
            HashSet::from(["img".to_string()])
        );
        // Records that disappear are pruned.
        let mut snapshot = store.snapshot.clone();
        Arc::make_mut(&mut snapshot.records).retain(|r| r.id != "img");
        store.apply_snapshot(snapshot);
        assert_eq!(store.selection.focused_id, None);
        assert_eq!(move_id(&order, None, NavKey::Up).as_deref(), Some("img"));
        assert_eq!(
            range_ids(&order, Some("zzz"), "tun"),
            HashSet::from(["tun".to_string()])
        );
    }

    #[test]
    fn domain_tree_derivation() {
        let mut rows = sample();
        rows.push(row("p2", "GET", "https://api.example.com/v1/items/42", 6.0));
        rows.push(row("p3", "GET", "https://api.example.com/v2", 7.0));
        let store = store_with(rows);
        let tree = store.domain_tree_items();
        let hosts: Vec<&str> = tree.iter().map(|n| n.host.as_str()).collect();
        assert_eq!(
            hosts,
            [
                "api.example.com",
                "cdn.example.com",
                "example.test",
                "secure.example.org"
            ]
        );
        let api = &tree[0];
        assert_eq!(api.count, 3);
        assert_eq!(
            api.children
                .iter()
                .map(|c| c.label.as_str())
                .collect::<Vec<_>>(),
            ["/v1", "/v2"]
        );
        let v1 = &api.children[0];
        assert_eq!((v1.count, v1.path.as_deref()), (2, Some("/v1")));
        assert_eq!(
            v1.children
                .iter()
                .map(|c| c.path.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["/v1/items", "/v1/stream"]
        );
        let secure = tree
            .iter()
            .find(|n| n.host == "secure.example.org")
            .unwrap();
        assert_eq!(secure.encrypted, Some(1));
        assert!(secure.children.is_empty());
        let mut filtered_store = store;
        filtered_store.filters.sidebar_query = "CDN".into();
        assert_eq!(filtered_store.domain_tree_items().len(), 1);

        // Busiest 40 kept, then ordered by label; the rest counted in `more`.
        let many: Vec<StateRow> = (0..45)
            .map(|i| {
                let mut r = row(
                    &format!("m{i}"),
                    "GET",
                    &format!("https://big.example.com/p{i:02}"),
                    i as f64,
                );
                if i < 5 {
                    r.url = "https://big.example.com/hot".into();
                }
                r
            })
            .collect();
        let tree = build_domain_tree(&many, &HashSet::new());
        assert_eq!(tree[0].children.len(), 40);
        assert_eq!(tree[0].more, 1);
        assert!(tree[0].children.iter().any(|c| c.label == "/hot"));
    }

    #[test]
    fn column_resize_clamping_and_config() {
        let mut store = AppStore::default();
        assert_eq!(store.resize_column(ColumnId::Method, 10.0), 48);
        assert_eq!(store.resize_column(ColumnId::Method, 5000.0), 900);
        assert_eq!(store.nudge_column(ColumnId::Method, -10), 890);
        store.reset_column(ColumnId::Method);
        let config = store.column_config(Some(1400.0));
        let ids: Vec<&str> = config.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["method", "request", "time", "ssl", "device", "fields"]
        );
        let fixed = 104.0 + 100.0 + 52.0 + 120.0 + 320.0;
        let request = config.iter().find(|c| c.id == ColumnId::Request).unwrap();
        assert_eq!(request.width, 1400.0 - fixed - 62.0);
        let narrow = store.column_config(Some(500.0));
        assert_eq!(narrow[1].width, 320.0, "request column never below 320");
        store.sort_by(ColumnId::Time);
        assert_eq!(store.column_config(None)[2].sort, Some(SortDirection::Asc));
        // Column menu: cannot remove the last visible column.
        store.prefs.columns = vec![ColumnId::Method];
        assert!(!store.toggle_column(ColumnId::Method));
        assert!(store.toggle_column(ColumnId::Status));
        assert!(store.move_column_by(ColumnId::Status, -1));
        assert_eq!(
            store.prefs.columns,
            vec![ColumnId::Status, ColumnId::Method]
        );
    }

    #[test]
    fn delete_with_undo_and_commit() {
        let mut store = store_with(sample());
        store.update_table_selection(SelectionInput::Only("post".into()));
        assert_eq!(store.request_delete(vec!["post".into()]), None);
        assert_eq!(
            store.selection.focused_id.as_deref(),
            Some("tun"),
            "selection moves to the next row"
        );
        assert_eq!(store.filtered_records().len(), 3);
        assert_eq!(
            store.toasts.back().unwrap().toast.message,
            "Request deleted"
        );
        assert!(store.undo_delete());
        assert_eq!(store.filtered_records().len(), 4);
        assert!(store.toasts.is_empty());
        store.request_delete(vec!["sse".into(), "img".into()]);
        assert_eq!(
            store.toasts.back().unwrap().toast.message,
            "2 requests deleted"
        );
        let flushed = store.request_delete(vec!["tun".into()]);
        assert_eq!(flushed, Some(vec!["sse".to_string(), "img".to_string()]));
        let later = Instant::now() + Duration::from_secs(6);
        assert_eq!(store.expire_toasts(later), Some(vec!["tun".to_string()]));
    }

    #[test]
    fn window_registry_singletons_and_gates() {
        let mut registry: WindowRegistry<u32> = WindowRegistry::default();
        let settings = UtilityWindowRoute::Settings { section: None };
        assert_eq!(
            registry.decide(&settings),
            WindowOpenDecision::OpenNew { focus: true }
        );
        registry.register(WindowKey::Settings, 7);
        assert_eq!(
            registry.decide(&settings),
            WindowOpenDecision::Existing {
                handle: 7,
                focus: true
            }
        );
        let auto = UtilityWindowRoute::Paused {
            token: Some("g1".into()),
            automatic: true,
        };
        assert_eq!(
            registry.decide(&auto),
            WindowOpenDecision::OpenNew { focus: true }
        );
        registry.register(WindowKey::Paused, 8);
        assert_eq!(
            registry.decide(&auto),
            WindowOpenDecision::Existing {
                handle: 8,
                focus: true
            },
            "arrivals bring the Breakpoints window forward"
        );
        // Rule windows are keyed by record.
        registry.register(WindowKey::Breakpoints { record_id: None }, 9);
        let from_record = UtilityWindowRoute::Breakpoints {
            record_id: Some("r1".into()),
        };
        assert_eq!(
            registry.decide(&from_record),
            WindowOpenDecision::OpenNew { focus: true }
        );
        assert_eq!(registry.unregister(7), Some(WindowKey::Settings));
        for i in 0..10u32 {
            registry.register(
                WindowKey::DetachedInspector {
                    record_id: format!("r{i}"),
                },
                100 + i,
            );
        }
        assert_eq!(registry.decide(&settings), WindowOpenDecision::LimitReached);
        assert_eq!(
            registry.decide(&UtilityWindowRoute::Paused {
                token: None,
                automatic: true
            }),
            WindowOpenDecision::Existing {
                handle: 8,
                focus: true
            }
        );

        let gate = |t: &str| PendingGate {
            token: t.into(),
            record_id: "r".into(),
            stage: "request".into(),
            value: serde_json::Value::Null,
            url: None,
            method: None,
            matched_rules: Vec::new(),
            paused_at: None,
        };
        let mut gates: WindowRegistry<u32> = WindowRegistry::default();
        assert_eq!(
            gates.sync_pending_gates(&[gate("a")], false),
            Some("a".into())
        );
        assert_eq!(
            gates.sync_pending_gates(&[gate("a")], false),
            None,
            "dismissed gates stay dismissed"
        );
        assert_eq!(
            gates.sync_pending_gates(&[gate("a"), gate("b")], false),
            Some("b".into())
        );
        assert_eq!(
            gates.sync_pending_gates(&[gate("c")], true),
            None,
            "nothing opens while paused"
        );
    }

    #[test]
    fn snapshot_routes_new_gates_without_focus() {
        let mut store = AppStore::default();
        let mut snapshot = EngineSnapshot::default();
        Arc::make_mut(&mut snapshot.settings).proxy_running = true;
        snapshot.pending.push(PendingGate {
            token: "t1".into(),
            record_id: "r1".into(),
            stage: "response".into(),
            value: serde_json::Value::Null,
            url: None,
            method: None,
            matched_rules: Vec::new(),
            paused_at: None,
        });
        let events = store.apply_event(UiEvent::StateUpdated(Box::new(snapshot)));
        let route = UtilityWindowRoute::Paused {
            token: Some("t1".into()),
            automatic: true,
        };
        assert!(events.contains(&StoreEvent::RouteRequested(route.clone())));
        assert_eq!(store.take_routes(), vec![route]);
    }

    #[test]
    fn status_inspector_and_chips() {
        let mut store = store_with(sample());
        assert_eq!(store.capture_status(), CaptureStatus::Recording);
        assert_eq!(store.proxy_address(), "127.0.0.1:9090");
        Arc::make_mut(&mut store.snapshot.settings)
            .settings
            .capture_paused = true;
        assert_eq!(
            store.capture_status().footer_label(),
            "Paused · rules bypassed"
        );
        Arc::make_mut(&mut store.snapshot.settings).proxy_running = false;
        assert_eq!(store.capture_status(), CaptureStatus::Stopped);
        assert_eq!(store.proxy_address(), "");
        store.apply_event(UiEvent::ConnectionLost("refused".into()));
        assert_eq!(store.capture_status(), CaptureStatus::Disconnected);

        store.prefs.inspector_position = InspectorPosition::Right;
        let layout = store.inspector_layout(800.0, 700.0);
        assert_eq!(layout.position, InspectorPosition::Below);
        assert!(layout.right_disabled);
        store.choose_inspector_position(InspectorPosition::Right);
        assert!(
            store.prefs.inspector_hidden,
            "re-clicking the active position hides it"
        );
        store.choose_inspector_position(InspectorPosition::Below);
        assert!(!store.prefs.inspector_hidden);
        store.drag_inspector_width(100.0, 1400.0);
        assert!(store.prefs.inspector_hidden);
        assert_eq!(store.prefs.inspector_width, 440.0, "stored width kept");

        Arc::make_mut(&mut store.snapshot.settings)
            .settings
            .tls_domains = vec!["*.example.com".into()];
        store.snapshot.productivity.fields = 2;
        let labels: Vec<String> = store
            .active_tool_chips()
            .iter()
            .map(|c| c.label())
            .collect();
        assert_eq!(labels, ["Custom fields · 2", "SSL inspection · 1"]);

        let apps = store.applications();
        assert_eq!(apps.last().unwrap().id, UNKNOWN_APPLICATION_ID);
        assert_eq!(apps[0].name, "Example");
        assert_eq!(store.device_display_name("ios-simulator:ABC"), "iPhone 17");
        assert_eq!(store.device_display_name("127.0.0.1"), "Mac");
        assert_eq!(store.device_display_name("::1"), "Mac");
        assert_eq!(store.device_display_name("localhost"), "Mac");
        assert!(!is_address_device("ios-simulator:ABC"));
        assert_eq!(format_duration(1234.0), "1.23 s");
        assert_eq!(format_duration(12.0), "12.00 ms");
        assert_eq!(format_request_time(f64::NAN), "—");
        assert_eq!(format_request_time(1.5).len(), 12);
    }

    #[test]
    fn incoming_rows_are_tracked_after_first_snapshot() {
        let mut store = store_with(vec![row("a", "GET", "http://x.test/", 1.0)]);
        assert!(store.incoming_ids.is_empty());
        let mut snapshot = store.snapshot.clone();
        Arc::make_mut(&mut snapshot.records)
            .insert(0, Arc::new(row("b", "GET", "http://x.test/b", 2.0)));
        store.apply_snapshot(snapshot);
        assert_eq!(store.incoming_ids, HashSet::from(["b".to_string()]));
    }

    // --- incremental store vs the previous (from-scratch) behavior ---------------------------

    /// The original per-snapshot domain-tree builder, kept as the oracle for [`DomainAgg`].
    struct RefNode {
        host: String,
        path: Option<String>,
        label: String,
        count: usize,
        encrypted: Option<usize>,
        kids: BTreeMap<String, RefNode>,
    }

    /// `buildDomainTree(records, {depth: 2, hidden})`: hosts by name; each level keeps the 40
    /// busiest children, then orders them by label so rows do not move as traffic arrives.
    fn reference_domain_tree<'a>(
        rows: impl IntoIterator<Item = &'a StateRow>,
        hidden: &HashSet<String>,
    ) -> Vec<DomainNode> {
        let mut hosts: BTreeMap<String, RefNode> = BTreeMap::new();
        for row in rows {
            let (host, segments) = record_host_segments(row);
            if host.is_empty() || hidden.contains(&host) {
                continue;
            }
            let node = hosts.entry(host.clone()).or_insert_with(|| RefNode {
                host: host.clone(),
                path: None,
                label: host.clone(),
                count: 0,
                encrypted: Some(0),
                kids: BTreeMap::new(),
            });
            node.count += 1;
            if is_tunnel(row) || row.is_encrypted == Some(true) {
                *node.encrypted.get_or_insert(0) += 1;
            }
            let mut parent = node;
            for i in 0..DOMAIN_TREE_DEPTH.min(segments.len()) {
                let path = format!("/{}", segments[..=i].join("/"));
                let child = parent.kids.entry(path.clone()).or_insert_with(|| RefNode {
                    host: host.clone(),
                    path: Some(path.clone()),
                    label: format!("/{}", segments[i]),
                    count: 0,
                    encrypted: None,
                    kids: BTreeMap::new(),
                });
                child.count += 1;
                parent = child;
            }
        }
        fn finish(node: RefNode) -> DomainNode {
            let mut sorted: Vec<RefNode> = node.kids.into_values().collect();
            sorted.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
            let total = sorted.len();
            sorted.truncate(DOMAIN_TREE_MAX_CHILDREN);
            sorted.sort_by(|a, b| a.label.cmp(&b.label));
            let kept = sorted.len();
            DomainNode {
                host: node.host,
                path: node.path,
                label: node.label,
                count: node.count,
                encrypted: node.encrypted,
                children: sorted.into_iter().map(finish).collect(),
                more: total - kept,
            }
        }
        hosts.into_values().map(finish).collect()
    }

    /// Tiny deterministic generator so the scenario below is reproducible.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) % bound.max(1)
        }
    }

    fn scenario_row(n: u64, rng: &mut Lcg) -> StateRow {
        let host = [
            "api.example.com",
            "cdn.example.net",
            "auth.test",
            "10.0.0.7:8080",
        ][rng.next(4) as usize];
        let path = ["v1/items", "v1/users/42", "login", "static/app.js", ""][rng.next(5) as usize];
        let mut r = row(
            &format!("r{n}"),
            ["GET", "POST", "PUT"][rng.next(3) as usize],
            &format!("https://{host}/{path}"),
            n as f64,
        );
        r.rev = 1;
        r.device = ["127.0.0.1", "192.168.1.5", "192.168.1.9"][rng.next(3) as usize].into();
        r.status_code = Some([200, 201, 404, 500][rng.next(4) as usize]);
        r.is_sse = rng.next(7) == 0;
        r.is_encrypted = (rng.next(5) == 0).then_some(true);
        if rng.next(3) == 0 {
            r.application = Some(ApplicationInfo {
                id: Some(format!("app{}", rng.next(3))),
                name: Some(format!("App {}", rng.next(3))),
                ..ApplicationInfo::default()
            });
        }
        if rng.next(2) == 0 {
            let dev = rng.next(4);
            r.device_id = Some(format!("ios-simulator:sim{dev}"));
            r.device_platform = [Some("ios"), Some("android"), None, Some("mac")]
                [rng.next(4) as usize]
                .map(str::to_string);
            r.device_name = (rng.next(3) != 0).then(|| format!("Sim {}", rng.next(3)));
        }
        r
    }

    fn snapshot_of(rows: Vec<StateRow>, revision: u64) -> EngineSnapshot {
        let mut snapshot = EngineSnapshot {
            records: shared_rows(rows),
            revision,
            ..Default::default()
        };
        Arc::make_mut(&mut snapshot.settings).proxy_running = true;
        snapshot
    }

    /// A store that sees only `snapshot`: no history, no incremental state.
    fn cold_store(incremental: &AppStore, snapshot: &EngineSnapshot) -> AppStore {
        let mut cold = AppStore::default();
        cold.filters = incremental.filters.clone();
        cold.sort = incremental.sort;
        cold.prefs.hidden_domains = incremental.prefs.hidden_domains.clone();
        cold.apply_snapshot(snapshot.clone());
        cold
    }

    fn assert_stores_agree(store: &AppStore, cold: &AppStore, step: usize) {
        assert_eq!(
            store.visible_ids(),
            cold.visible_ids(),
            "visible ids @{step}"
        );
        assert_eq!(
            store.filtered_count(),
            cold.filtered_count(),
            "count @{step}"
        );
        let rows = store.filtered_and_sorted_rows_rc();
        let cold_rows = cold.filtered_and_sorted_rows_rc();
        assert_eq!(rows.len(), cold_rows.len(), "row count @{step}");
        for (a, b) in rows.iter().zip(cold_rows.iter()) {
            assert_eq!(**a, **b, "row content @{step}");
        }
        assert_eq!(
            store.domain_tree_items(),
            cold.domain_tree_items(),
            "tree @{step}"
        );
        assert_eq!(store.applications(), cold.applications(), "apps @{step}");
        assert_eq!(
            store.library_counts(),
            cold.library_counts(),
            "libs @{step}"
        );
        let mut dev = store.devices();
        let mut cold_dev = cold.devices();
        dev.sort_by(|a, b| a.id.cmp(&b.id));
        cold_dev.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(dev, cold_dev, "devices @{step}");
        if store.device_agg.valid_for(store.records_version) {
            assert_eq!(
                store.device_agg.devices(),
                traffic_devices(&store.snapshot.records),
                "incremental devices @{step}"
            );
        }
        for record in store.snapshot.records.iter() {
            assert_eq!(
                store.row_by_id(&record.id),
                Some(record.as_ref()),
                "row_by_id @{step}"
            );
        }
    }

    #[test]
    fn domain_agg_matches_the_reference_tree_through_adds_and_removals() {
        let mut rng = Lcg(7);
        let mut live: Vec<StateRow> = Vec::new();
        let mut agg = DomainAgg::default();
        let hidden_sets = [HashSet::new(), HashSet::from(["auth.test".to_string()])];
        for n in 0..300u64 {
            if live.len() > 20 && rng.next(3) == 0 {
                let gone = live.remove(rng.next(live.len() as u64) as usize);
                agg.remove(&gone);
            } else {
                let added = scenario_row(n, &mut rng);
                agg.add(&added);
                live.push(added);
            }
            for hidden in &hidden_sets {
                assert_eq!(
                    agg.tree(hidden),
                    reference_domain_tree(&live, hidden),
                    "step {n}"
                );
                assert_eq!(
                    build_domain_tree(&live, hidden),
                    reference_domain_tree(&live, hidden)
                );
            }
        }
    }

    #[test]
    fn row_diff_aligns_prepends_trims_and_falls_back_for_deletes() {
        let rows: Vec<Arc<StateRow>> = (0..6)
            .map(|n| Arc::new(row(&format!("r{n}"), "GET", "http://a.test/", n as f64)))
            .collect();
        // Newest first: prepend two, trim one from the tail.
        let mut next = vec![
            Arc::new(row("n2", "GET", "http://a.test/", 9.0)),
            Arc::new(row("n1", "GET", "http://a.test/", 8.0)),
        ];
        next.extend(rows[..5].iter().cloned());
        let d = diff_rows(&rows, &next);
        assert_eq!(d.added, 2);
        assert_eq!(d.removed, vec![5]);
        assert_eq!(d.changed, 0);
        assert!(!d.identity && !d.identical());
        assert_eq!(&d.prev[..4], &[None, None, Some(0), Some(1)]);

        // Identical snapshot.
        let same = diff_rows(&rows, &rows);
        assert!(same.identical() && same.identity);

        // Same ids, one edited row: changed but in place.
        let mut edited = rows.clone();
        Arc::make_mut(&mut edited[3]).status_code = Some(500);
        let d = diff_rows(&rows, &edited);
        assert_eq!((d.added, d.changed, d.removed.len()), (0, 1, 0));
        assert!(d.identity && !d.identical());
        assert!(d.same.iter().enumerate().all(|(i, same)| *same == (i != 3)));

        // A delete in the middle breaks the alignment and uses the id index.
        let mut deleted = rows.clone();
        deleted.remove(2);
        let d = diff_rows(&rows, &deleted);
        assert_eq!(d.removed, vec![2]);
        assert_eq!(d.added, 0);
        assert_eq!(d.prev, vec![Some(0), Some(1), Some(3), Some(4), Some(5)]);

        // Everything replaced.
        let fresh = vec![Arc::new(row("x", "GET", "http://a.test/", 1.0))];
        let d = diff_rows(&rows, &fresh);
        assert_eq!((d.added, d.removed.len()), (1, 6));
        // From and to empty.
        assert_eq!(diff_rows(&[], &rows).added, 6);
        assert_eq!(diff_rows(&rows, &[]).removed.len(), 6);
        assert!(diff_rows(&[], &[]).identical());
    }

    /// Reference id match between two row lists.
    fn reference_prev(
        old: &[Arc<StateRow>],
        new: &[Arc<StateRow>],
    ) -> (Vec<Option<usize>>, Vec<usize>) {
        let index: HashMap<&str, usize> = old
            .iter()
            .enumerate()
            .map(|(i, r)| (r.id.as_str(), i))
            .collect();
        let prev: Vec<Option<usize>> = new
            .iter()
            .map(|r| index.get(r.id.as_str()).copied())
            .collect();
        let kept: HashSet<usize> = prev.iter().flatten().copied().collect();
        let removed = (0..old.len()).filter(|i| !kept.contains(i)).collect();
        (prev, removed)
    }

    #[test]
    fn row_diff_handles_middle_eviction_and_moves_like_a_full_id_match() {
        // Engine order: newest first.
        let rows: Vec<Arc<StateRow>> = (0..10)
            .rev()
            .map(|n| Arc::new(row(&format!("r{n}"), "GET", "http://a.test/", n as f64)))
            .collect();
        // Two prepends, two middle evictions (limited and inspected groups evict independently).
        let mut next = vec![
            Arc::new(row("n2", "GET", "http://a.test/", 12.0)),
            Arc::new(row("n1", "GET", "http://a.test/", 11.0)),
        ];
        next.extend(
            rows.iter()
                .filter(|r| r.id != "r6" && r.id != "r2")
                .cloned(),
        );
        let d = diff_rows(&rows, &next);
        let (prev, removed) = reference_prev(&rows, &next);
        assert_eq!((d.prev.clone(), d.removed.clone()), (prev, removed));
        assert_eq!((d.added, d.changed, d.removed.len()), (2, 0, 2));
        assert!(d.sorted && !d.identity);

        // A row whose start time changed moves; it is matched by id, not reported as add+remove.
        let mut moved = rows.clone();
        let mut bumped = (*moved.remove(7)).clone();
        bumped.started_at = 50.0;
        moved.insert(0, Arc::new(bumped));
        let d = diff_rows(&rows, &moved);
        let (prev, removed) = reference_prev(&rows, &moved);
        assert_eq!((d.prev.clone(), d.removed.clone()), (prev, removed));
        assert_eq!((d.added, d.removed.len(), d.changed), (0, 0, 1));
        assert!(d.sorted && !d.identity);

        // Unsorted input is still diffed correctly (it only loses the fast alignment).
        let mut shuffled = rows.clone();
        shuffled.reverse();
        let d = diff_rows(&rows, &shuffled);
        let (prev, removed) = reference_prev(&rows, &shuffled);
        assert_eq!((d.prev.clone(), d.removed.clone()), (prev, removed));
        assert!(!d.sorted);
    }

    #[test]
    fn row_diff_matches_a_full_id_match_over_random_sequences() {
        let mut rng = Lcg(2024);
        let mut live: Vec<StateRow> = Vec::new();
        let mut next_id = 0u64;
        let mut previous: Vec<Arc<StateRow>> = Vec::new();
        for step in 0..400 {
            for _ in 0..rng.next(6) {
                match rng.next(5) {
                    0 | 1 => {
                        // new row at an arbitrary time, ties included
                        live.push(row(
                            &format!("q{next_id}"),
                            "GET",
                            "http://a.test/",
                            rng.next(30) as f64,
                        ));
                        next_id += 1;
                    }
                    2 if !live.is_empty() => {
                        live.remove(rng.next(live.len() as u64) as usize);
                    }
                    3 if !live.is_empty() => {
                        let ix = rng.next(live.len() as u64) as usize;
                        live[ix].started_at = rng.next(30) as f64; // moves the row
                    }
                    4 if !live.is_empty() => {
                        let ix = rng.next(live.len() as u64) as usize;
                        live[ix].status_code = Some(500);
                        live[ix].rev += 1;
                    }
                    _ => {}
                }
            }
            let mut sorted = live.clone();
            sorted.sort_by(row_order_cmp);
            let current: Vec<Arc<StateRow>> = sorted.into_iter().map(Arc::new).collect();
            let d = diff_rows(&previous, &current);
            let (prev, removed) = reference_prev(&previous, &current);
            assert_eq!(d.prev, prev, "prev @{step}");
            assert_eq!(d.removed, removed, "removed @{step}");
            assert!(d.sorted, "engine order @{step}");
            previous = current;
        }
    }

    fn row_order_cmp(a: &StateRow, b: &StateRow) -> std::cmp::Ordering {
        super::row_order(a, b)
    }

    #[test]
    fn device_agg_matches_the_full_recompute_over_random_sequences() {
        let mut rng = Lcg(99);
        let mut live: Vec<StateRow> = Vec::new();
        let mut agg = DeviceAgg::default();
        let mut order: Vec<String> = Vec::new();
        let mut next_id = 0u64;
        for step in 0..500u64 {
            for _ in 0..=rng.next(4) {
                match rng.next(6) {
                    0 | 1 | 2 => {
                        let mut r = scenario_row(next_id, &mut rng);
                        r.started_at = rng.next(40) as f64; // ties and out-of-order arrival
                        if rng.next(25) == 0 {
                            r.started_at = f64::NAN;
                        }
                        next_id += 1;
                        agg.add(&r);
                        live.push(r);
                        live.sort_by(row_order_cmp);
                    }
                    3 if !live.is_empty() => {
                        let gone = live.remove(rng.next(live.len() as u64) as usize);
                        agg.remove(&gone);
                    }
                    4 if !live.is_empty() => {
                        // device fields change in place (platform learned, name resolved)
                        let ix = rng.next(live.len() as u64) as usize;
                        let old = live[ix].clone();
                        live[ix].device_platform =
                            Some(["ios", "android", "mac"][rng.next(3) as usize].into());
                        live[ix].device_name = Some(format!("Name {}", rng.next(3)));
                        live[ix].device_id = Some(format!("android-emulator:e{}", rng.next(3)));
                        agg.remove(&old);
                        agg.add(&live[ix]);
                    }
                    _ => {}
                }
            }
            let full = traffic_devices(&live);
            assert_eq!(agg.devices(), full, "devices @{step}");
            let (order_full, sorted_full) = stable_device_order(full, &order, &live);
            let (order_inc, sorted_inc) = agg.stable_order(&order);
            assert_eq!(order_inc, order_full, "order @{step}");
            assert_eq!(sorted_inc, sorted_full, "sorted devices @{step}");
            order = order_full;
        }
    }

    #[test]
    fn snapshot_sequences_match_a_cold_store() {
        let mut rng = Lcg(42);
        let mut next_id = 0u64;
        let mut rows: Vec<StateRow> = Vec::new();
        let mut store = AppStore::default();
        let mut previous_ids: HashSet<String> = HashSet::new();
        let mut selected: Vec<String> = Vec::new();

        for step in 0..120usize {
            // Engine-side mutation for this step.
            match rng.next(6) {
                0 => {} // identical snapshot
                1 => {
                    // content edit: same ids, bumped rev
                    if !rows.is_empty() {
                        let ix = rng.next(rows.len() as u64) as usize;
                        rows[ix].status_code = Some(418);
                        rows[ix].rev += 1;
                        rows[ix].event_count += 1;
                    }
                }
                2 => {
                    // delete from the middle
                    if rows.len() > 3 {
                        rows.remove(rng.next(rows.len() as u64) as usize);
                    }
                }
                3 => {
                    // pin flip from the engine
                    if !rows.is_empty() {
                        let ix = rng.next(rows.len() as u64) as usize;
                        rows[ix].pinned = !rows[ix].pinned;
                        rows[ix].rev += 1;
                    }
                }
                _ => {
                    for _ in 0..=rng.next(5) {
                        rows.insert(0, scenario_row(next_id, &mut rng));
                        next_id += 1;
                    }
                }
            }
            rows.truncate(40); // retention trims the tail
            // UI-side state changes.
            if step == 20 {
                store.filters.library = Library::Pinned;
            }
            if step == 40 {
                store.filters.library = Library::All;
                store.sort = Some(SortState {
                    column: ColumnId::Status,
                    direction: SortDirection::Desc,
                });
            }
            if step == 60 {
                store.sort = None;
                store.filters.device = Some("192.168.1.5".into());
            }
            if step == 80 {
                store.filters.device = None;
                store.prefs.hidden_domains = vec!["auth.test".into()];
            }

            let snapshot = snapshot_of(rows.clone(), step as u64);
            let ids_now: HashSet<String> = snapshot.records.iter().map(|r| r.id.clone()).collect();
            let events = store.apply_event(UiEvent::StateUpdated(Box::new(snapshot.clone())));
            assert!(
                !events.is_empty() || step > 0,
                "first snapshot always reports"
            );

            // Seen/new markers: ids that were not in the previous snapshot (none on the first).
            let expected_new: HashSet<String> = if step == 0 {
                HashSet::new()
            } else {
                ids_now.difference(&previous_ids).cloned().collect()
            };
            assert_eq!(store.incoming_ids, expected_new, "incoming @{step}");
            previous_ids = ids_now.clone();

            // Selection follows ids across snapshots and prunes vanished ones.
            selected.retain(|id| ids_now.contains(id));
            let held: HashSet<String> = store.selection.selected_ids.iter().cloned().collect();
            assert_eq!(
                held,
                selected.iter().cloned().collect::<HashSet<_>>(),
                "selection @{step}"
            );
            if step % 7 == 0 {
                let visible = store.visible_ids();
                if let Some(pick) = visible
                    .get(rng.next(visible.len() as u64) as usize)
                    .cloned()
                {
                    store.update_table_selection(SelectionInput::Click {
                        id: pick.clone(),
                        shift: false,
                        toggle: false,
                    });
                    selected = vec![pick];
                }
            }

            let cold = cold_store(&store, &snapshot);
            assert_stores_agree(&store, &cold, step);
            assert!(
                store.device_agg.valid_for(store.records_version),
                "engine-ordered rows keep the device summary live @{step}"
            );
        }
    }

    #[test]
    fn engine_pin_and_optimistic_pin_agree_with_a_cold_store() {
        let mut store = store_with(sample());
        let ids = vec!["sse".to_string()];
        let baseline = store.library_counts().2;
        let baseline_ids = store.visible_ids();
        store.set_rows_pinned(&ids, true);
        assert_eq!(
            store.library_counts().2,
            baseline + 1,
            "optimistic pin updates the count"
        );
        store.filters.library = Library::Pinned;
        assert!(store.visible_ids().contains(&"sse".to_string()));
        let _ = baseline_ids;
        // The engine confirms with a bumped row revision.
        let mut snapshot = store.snapshot.clone();
        for row in Arc::make_mut(&mut snapshot.records) {
            if row.id == "sse" {
                Arc::make_mut(row).rev += 1;
            }
        }
        store.apply_snapshot(snapshot.clone());
        assert!(store.visible_ids().contains(&"sse".to_string()));
        // The engine rejects the pin: its row is unpinned again and wins.
        let mut rejected = snapshot;
        for row in Arc::make_mut(&mut rejected.records) {
            Arc::make_mut(row).pinned = false;
        }
        store.apply_snapshot(rejected);
        assert!(store.visible_ids().is_empty());
        assert_eq!(store.library_counts().2, 0);
    }

    #[test]
    fn unchanged_snapshots_and_background_record_updates_wake_nothing() {
        let mut store = store_with(sample());
        let snapshot = store.snapshot.clone();
        assert!(
            store
                .apply_event(UiEvent::StateUpdated(Box::new(snapshot)))
                .is_empty(),
            "an identical snapshot changes nothing observable"
        );
        let update = |id: &str| UiEvent::RecordUpdated {
            record_id: id.into(),
            revision: 9,
        };
        assert!(
            store.apply_event(update("sse")).is_empty(),
            "invisible record"
        );
        assert!(
            store
                .apply_event(UiEvent::SseEventsAppended {
                    record_id: "sse".into(),
                    event_count: 4,
                })
                .is_empty()
        );

        store.update_table_selection(SelectionInput::Click {
            id: "sse".into(),
            shift: false,
            toggle: false,
        });
        let events = store.apply_event(update("sse"));
        assert!(events.contains(&StoreEvent::Changed));
        assert!(events.contains(&StoreEvent::RecordInvalidated("sse".into())));
        assert!(
            store.apply_event(update("other")).is_empty(),
            "unrelated records still wake nothing"
        );

        // A real change wakes views, and a pending route is never swallowed.
        let mut changed = store.snapshot.clone();
        {
            let row = Arc::make_mut(&mut Arc::make_mut(&mut changed.records)[0]);
            row.status_code = Some(502);
            row.rev += 1;
        }
        assert!(
            store
                .apply_event(UiEvent::StateUpdated(Box::new(changed)))
                .contains(&StoreEvent::Changed)
        );
        store.pending_routes.push_back(UtilityWindowRoute::About);
        assert!(
            store
                .apply_event(update("other"))
                .contains(&StoreEvent::RouteRequested(UtilityWindowRoute::About))
        );
    }

    #[test]
    fn disconnected_store_reconnects_even_when_rows_are_identical() {
        let mut store = store_with(sample());
        let snapshot = store.snapshot.clone();
        store.apply_event(UiEvent::ConnectionLost("down".into()));
        assert!(!store.connected);
        let events = store.apply_event(UiEvent::StateUpdated(Box::new(snapshot)));
        assert!(events.contains(&StoreEvent::Changed));
        assert!(store.connected && store.connection_error.is_none());
    }

    #[test]
    fn unchanged_rows_share_their_rc_and_value_edits_keep_grouping_caches() {
        let mut store = store_with(sample());
        let before = store.filtered_and_sorted_rows_rc();
        let devices = store.devices_rc();
        let apps = store.applications_rc();
        let (_, tree) = store.cached_domain_tree();

        let mut snapshot = store.snapshot.clone();
        let edited = snapshot.records.len() - 1;
        {
            let row = Arc::make_mut(&mut Arc::make_mut(&mut snapshot.records)[edited]);
            row.status_code = Some(503);
            row.rev += 1;
        }
        store.apply_snapshot(snapshot);

        let after = store.filtered_and_sorted_rows_rc();
        assert_eq!(before.len(), after.len());
        for (a, b) in before.iter().zip(after.iter()) {
            if b.id == store.snapshot.records[edited].id {
                assert!(!Rc::ptr_eq(a, b));
                assert_eq!(b.status_code, Some(503));
            } else {
                assert!(Rc::ptr_eq(a, b), "{} must not be re-cloned", a.id);
            }
        }
        assert!(
            Rc::ptr_eq(&devices, &store.devices_rc()),
            "devices not rebuilt"
        );
        assert!(
            Rc::ptr_eq(&apps, &store.applications_rc()),
            "apps not rebuilt"
        );
        assert!(
            Rc::ptr_eq(&tree, &store.cached_domain_tree().1),
            "tree not rebuilt"
        );

        // A new host does rebuild the grouping.
        let mut snapshot = store.snapshot.clone();
        Arc::make_mut(&mut snapshot.records).insert(
            0,
            Arc::new(row("fresh", "GET", "https://brand-new.test/x", 99.0)),
        );
        store.apply_snapshot(snapshot);
        assert!(!Rc::ptr_eq(&tree, &store.cached_domain_tree().1));
        assert!(
            store
                .domain_tree_items()
                .iter()
                .any(|n| n.host == "brand-new.test")
        );
    }

    #[test]
    fn shared_arc_snapshot_fast_path_preserves_rows_and_skips_noop() {
        let mut store = store_with(sample());
        let rows_before = store.filtered_and_sorted_rows_rc();
        let records_arc = Arc::clone(&store.snapshot.records);

        // Identical snapshot sharing the same Arcs returns false and keeps everything intact.
        let identical = store.snapshot.clone();
        assert!(!store.apply_snapshot_changed(identical));
        assert!(Arc::ptr_eq(&records_arc, &store.snapshot.records));

        // Changing a non-row field while sharing records Arc keeps all row Rcs and records Arc.
        let mut settings_changed = store.snapshot.clone();
        settings_changed.revision += 1;
        Arc::make_mut(&mut settings_changed.settings)
            .settings
            .capture_paused = true;
        assert!(store.apply_snapshot_changed(settings_changed));
        assert!(Arc::ptr_eq(&records_arc, &store.snapshot.records));
        let rows_after = store.filtered_and_sorted_rows_rc();
        assert!(
            rows_before
                .iter()
                .zip(rows_after.iter())
                .all(|(a, b)| Rc::ptr_eq(a, b))
        );
    }

    #[test]
    fn overlay_closing_phase_handles_reduced_motion_and_reopen() {
        let mut store = AppStore::default();
        // Calling begin_closing_overlay when nothing is open is a no-op.
        assert_eq!(store.begin_closing_overlay(None, false), None);
        assert!(store.closing_overlay.is_none());

        // Non-host overlays clear immediately without a closing phase.
        store.open_overlay(ActiveOverlay::ColumnMenu);
        assert_eq!(store.begin_closing_overlay(None, false), None);
        assert_eq!(store.overlay, ActiveOverlay::None);
        assert!(store.closing_overlay.is_none());

        // Host overlay enters closing phase with generation when reduce_motion is false.
        store.open_overlay(ActiveOverlay::CommandPalette);
        let gen1 = store.begin_closing_overlay(None, false).unwrap();
        assert_eq!(store.overlay, ActiveOverlay::None);
        assert_eq!(
            store.closing_overlay.as_ref().unwrap().overlay,
            ActiveOverlay::CommandPalette
        );

        // Repeated dismiss during closing is a no-op (keeps active closing phase).
        assert_eq!(store.begin_closing_overlay(None, false), None);
        assert_eq!(store.closing_overlay.as_ref().unwrap().generation, gen1);

        // Reopening during closing clears closing_overlay and invalidates gen1.
        store.open_overlay(ActiveOverlay::ShortcutSheet);
        assert!(store.closing_overlay.is_none());
        assert!(!store.finish_closing_overlay(gen1));
        assert_eq!(store.overlay, ActiveOverlay::ShortcutSheet);

        // Second close produces gen2; stale gen1 cannot clear it, gen2 can.
        let gen2 = store.begin_closing_overlay(None, false).unwrap();
        assert_ne!(gen1, gen2);
        assert!(!store.finish_closing_overlay(gen1));
        assert!(store.closing_overlay.is_some());
        assert!(store.finish_closing_overlay(gen2));
        assert!(store.closing_overlay.is_none());

        // Reduced motion skips the closing phase immediately.
        store.open_overlay(ActiveOverlay::Confirm { id: "c1".into() });
        assert_eq!(store.begin_closing_overlay(None, true), None);
        assert_eq!(store.overlay, ActiveOverlay::None);
        assert!(store.closing_overlay.is_none());
    }

    #[test]
    fn toast_closing_phase_tracks_dismiss_undo_and_replacement() {
        let mut store = AppStore::default();
        let id1 = store.push_toast(Toast::new("Copied URL"), None);
        assert_eq!(store.toasts.len(), 1);
        assert!(store.closing_toasts.is_empty());

        // Replacing a normal toast moves the old one to closing_toasts.
        let id2 = store.push_toast(Toast::new("Copied cURL"), None);
        assert_eq!(store.toasts.len(), 1);
        assert_eq!(store.toasts[0].id, id2);
        assert_eq!(store.closing_toasts.len(), 1);
        assert_eq!(store.closing_toasts[0].entry.id, id1);
        let gen1 = store.closing_toasts[0].generation;
        assert!(store.finish_closing_toast(gen1));
        assert!(store.closing_toasts.is_empty());

        // Dismissing moves the toast out of `toasts` into `closing_toasts`.
        assert_eq!(store.dismiss_toast(id2), None);
        assert!(store.toasts.is_empty());
        assert_eq!(store.closing_toasts.len(), 1);
        assert_eq!(store.closing_toasts[0].entry.id, id2);
        assert!(store.clear_closing_toasts());
        assert!(store.closing_toasts.is_empty());

        // Undo delete clears `toasts` immediately while moving the toast to `closing_toasts`.
        store.request_delete(vec!["r1".into()]);
        assert!(store.undo_delete());
        assert!(store.toasts.is_empty());
        assert_eq!(store.closing_toasts.len(), 1);
    }

    #[test]
    fn security_prompt_closing_phase_respects_generation_and_reduced_motion() {
        let mut store = AppStore::default();
        let kind = ClosingSecurityPromptKind::Lan {
            request: LanPendingRequest {
                address: "192.0.2.10".into(),
                first_seen: 1.0,
                last_seen: 1.0,
                attempts: 2,
                denied: false,
            },
            device_name: None,
            waiting: 0,
            expiry: true,
        };
        assert_eq!(store.begin_closing_prompt(kind.clone(), true), None);
        assert!(store.closing_prompt.is_none());

        let gen1 = store.begin_closing_prompt(kind.clone(), false).unwrap();
        let gen2 = store.begin_closing_prompt(kind, false).unwrap();
        assert!(!store.finish_closing_prompt(gen1));
        assert!(store.closing_prompt.is_some());
        assert!(store.finish_closing_prompt(gen2));
        assert!(store.closing_prompt.is_none());
    }
    fn shell_rows() -> Vec<StateRow> {
        let app = |id: &str| ApplicationInfo {
            id: Some(id.into()),
            name: Some(id.into()),
            ..Default::default()
        };
        let mut sim_trip = row("sim-trip", "GET", "https://api.example.test/trips", 3.0);
        sim_trip.device_id = Some("ios-simulator:ABC".into());
        sim_trip.application = Some(app("com.example.trip"));
        let mut sim_maps = row("sim-maps", "GET", "https://maps.example.test/tiles", 2.0);
        sim_maps.device_id = Some("ios-simulator:ABC".into());
        sim_maps.application = Some(app("com.example.maps"));
        let mut mac_trip = row("mac-trip", "GET", "https://api.example.test/trips", 1.0);
        mac_trip.application = Some(app("com.example.trip"));
        vec![sim_trip, sim_maps, mac_trip]
    }

    #[test]
    fn shell_choices_merge_traffic_with_driver_devices_and_installed_apps() {
        let mut store = store_with(shell_rows());
        let sim = |id: &str, name: &str, state: &str| {
            serde_json::json!({
                "id": id,
                "kind": "iosSimulator",
                "name": name,
                "osVersion": "iOS 18.2",
                "model": null,
                "state": state,
                "capabilities": ["screenshot", "listApps"],
                "recording": false
            })
        };
        store.device_catalog = Some(
            serde_json::from_value(serde_json::json!({
                "devices": [
                    sim("ios-simulator:ABC", "iPhone 16", "booted"),
                    sim("ios-simulator:DEF", "iPad Air", "shutdown")
                ],
                "sources": []
            }))
            .unwrap(),
        );
        let choices = store.shell_device_choices();
        let ipad = choices
            .iter()
            .find(|c| c.id == "ios-simulator:DEF")
            .unwrap();
        assert_eq!(ipad.name, "iPad Air");
        assert_eq!(ipad.detail.as_deref(), Some("iOS 18.2 · Shut down"));
        let iphone = choices
            .iter()
            .find(|c| c.id == "ios-simulator:ABC")
            .unwrap();
        assert_eq!(iphone.detail.as_deref(), Some("iOS 18.2 · Booted"));
        assert_eq!(
            choices.last().map(|c| c.id.as_str()),
            Some("ios-simulator:DEF"),
            "devices without traffic come last"
        );

        store.select_shell_device(Some("ios-simulator:ABC".into()));
        assert_eq!(
            store.shell_catalog_device().map(|d| d.name.as_str()),
            Some("iPhone 16")
        );
        store.device_installed_apps.insert(
            "ios-simulator:ABC".into(),
            serde_json::from_value(serde_json::json!([
                {
                    "id": "app:ios-simulator:com.example.new",
                    "bundleId": "com.example.new",
                    "name": "New App",
                    "version": null,
                    "userInstalled": true
                },
                {
                    "id": "app:ios-simulator:com.apple.Maps",
                    "bundleId": "com.apple.Maps",
                    "name": "Maps",
                    "version": null,
                    "userInstalled": false
                }
            ]))
            .unwrap(),
        );
        let apps: Vec<_> = store
            .shell_app_choices()
            .into_iter()
            .map(|c| (c.id, c.detail))
            .collect();
        assert!(apps.contains(&(
            "app:ios-simulator:com.example.new".to_string(),
            Some("Installed".to_string())
        )));
        assert!(!apps.iter().any(|(id, _)| id.ends_with("com.apple.Maps")));
        store.select_shell_app(Some("app:ios-simulator:com.example.new".into()));
        assert_eq!(store.shell_app_bundle_id(), Some("com.example.new"));
        assert_eq!(
            store.shell_app_name("app:ios-simulator:com.example.new"),
            "New App"
        );
    }

    #[test]
    fn device_shell_is_off_by_default_and_env_override_wins() {
        let mut store = AppStore::default();
        assert!(!store.device_shell_enabled());
        store.prefs.device_shell.enabled = true;
        assert!(store.device_shell_enabled());
        store.device_shell_override = Some(false);
        assert!(!store.device_shell_enabled());
        store.prefs.device_shell.enabled = false;
        store.device_shell_override = Some(true);
        assert!(store.device_shell_enabled());
    }

    #[test]
    fn shell_context_drives_filters_and_sections() {
        let mut store = store_with(shell_rows());
        store.filters.device = Some("192.168.1.9".into());
        store.set_device_shell_enabled(true);
        assert_eq!(
            store.prefs.device_shell.device.as_deref(),
            Some("192.168.1.9"),
            "turning the shell on keeps the device in view"
        );

        store.select_shell_device(Some("ios-simulator:ABC".into()));
        store.select_shell_app(Some("com.example.trip".into()));
        assert_eq!(ids(&store.filtered_records()), ["sim-trip"]);
        assert!(!store.has_active_filters(), "context is not a filter");
        store.clear_all_filters();
        assert_eq!(store.filters.device.as_deref(), Some("ios-simulator:ABC"));
        assert_eq!(
            store.filters.application.as_deref(),
            Some("com.example.trip")
        );

        store.select_shell_device(Some("127.0.0.1".into()));
        assert_eq!(store.filters.application, None, "apps do not carry over");
        assert_eq!(
            store.prefs.device_shell.device.as_deref(),
            Some("127.0.0.1")
        );

        assert!(!store.select_shell_section(ShellSection::Logs));
        assert_eq!(store.shell_section(), ShellSection::Network);
        assert!(store.select_shell_section(ShellSection::Overview));
        assert_eq!(store.shell_section(), ShellSection::Overview);

        store.prefs.device_shell.section = ShellSection::Storage;
        store.select_shell_device(Some("ios-simulator:ABC".into()));
        assert_eq!(store.shell_section(), ShellSection::Storage);
        store.select_shell_device(None);
        assert_eq!(store.shell_device_kind(), DeviceKind::AllDevices);
        assert_eq!(store.shell_section(), ShellSection::Network);

        store.filters.device = None;
        store.restore_shell_context();
        assert_eq!(store.filters.device, None);
        store.prefs.device_shell.device = Some("ios-simulator:ABC".into());
        store.restore_shell_context();
        assert_eq!(store.filters.device.as_deref(), Some("ios-simulator:ABC"));
    }

    #[test]
    fn shell_applications_are_scoped_to_the_device() {
        let store = store_with(shell_rows());
        let names = |apps: Vec<ApplicationEntry>| {
            apps.into_iter()
                .map(|a| (a.id, a.count))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(store.shell_applications(Some("ios-simulator:ABC"))),
            [
                ("com.example.maps".to_string(), 1),
                ("com.example.trip".to_string(), 1)
            ]
        );
        assert_eq!(
            names(store.shell_applications(Some("127.0.0.1"))),
            [("com.example.trip".to_string(), 1)]
        );
        assert_eq!(
            names(store.shell_applications(None)),
            [
                ("com.example.maps".to_string(), 1),
                ("com.example.trip".to_string(), 2)
            ]
        );
        assert!(
            store
                .shell_applications(Some("android-device:none"))
                .is_empty()
        );
    }
}
