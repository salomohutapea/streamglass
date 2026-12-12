//! Per-change interactive MCP approval broker, generation guard, HMAC signing,
//! broad TLS pattern rejection, and mutation serialization (`electron/main.mjs` & `mcp-tools.mjs`).

use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use streamglass_core::{MapLocalRule, MapRemoteRule, RewriteRule, security};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, broadcast, oneshot};
use uuid::Uuid;

/// Error message returned when an interactive MCP approval prompt is denied or times out.
pub const DENIED_MESSAGE: &str = concat!(
    "Declined in Streamglass. The user did not approve this action; ",
    "do not retry it without asking them.",
);
/// Maximum duration an interactive approval prompt waits before auto-denying.
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);
/// Interactive approval timeout in milliseconds.
pub const APPROVAL_TIMEOUT_MS: i64 = 120_000;
/// Maximum number of concurrent pending interactive approval prompts.
pub const MAX_PENDING_APPROVALS: usize = 8;
/// Maximum number of detail lines allowed on an approval prompt.
pub const MAX_DETAIL_LINES: usize = 40;
/// Maximum UTF-16 length allowed per detail line on an approval prompt.
pub const MAX_DETAIL_LINE_CHARS: usize = 8192;
/// Maximum UTF-16 length allowed for the `source` preview of an approval prompt.
pub const MAX_SOURCE_CHARS: usize = 100_000;

static WILDCARD_TLS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\*\.[a-z0-9_-]+(?:\.[a-z0-9_-]+)+(?::([0-9]{1,5}))?$")
        .expect("valid wildcard tls regex")
});
static TRAILING_PORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":[^.]*$").expect("valid trailing port regex"));

/// Boxed future returned by [`ApprovalBroker::confirm`].
pub type ApprovalFuture<'a> = Pin<Box<dyn Future<Output = bool> + Send + 'a>>;

/// Categories of interactive user approval prompts (`SecurityPrompts.tsx`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalKind {
    Send,
    Redirect,
    Response,
    Unlock,
    Script,
    Workspace,
    Device,
    Other(String),
}

impl ApprovalKind {
    /// Return the wire/UI string identifier for this approval category.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Send => "send",
            Self::Redirect => "redirect",
            Self::Response => "response",
            Self::Unlock => "unlock",
            Self::Script => "script",
            Self::Workspace => "workspace",
            Self::Device => "device",
            Self::Other(s) => s.as_str(),
        }
    }

    /// Parse an [`ApprovalKind`], capping unknown categories at 32 characters.
    #[must_use]
    pub fn from_str_lossy(s: &str) -> Self {
        match s {
            "send" => Self::Send,
            "redirect" => Self::Redirect,
            "response" => Self::Response,
            "unlock" => Self::Unlock,
            "script" => Self::Script,
            "workspace" => Self::Workspace,
            "device" => Self::Device,
            other => Self::Other(other.chars().take(32).collect()),
        }
    }
}

impl fmt::Display for ApprovalKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<str> for ApprovalKind {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl FromStr for ApprovalKind {
    type Err = Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::from_str_lossy(s))
    }
}

/// Request submitted by a gated MCP tool to [`ApprovalBroker::confirm`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalInput {
    pub kind: ApprovalKind,
    pub title: String,
    pub detail: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Active pending approval entry surfaced to GPUI (`SecurityPrompts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApproval {
    pub id: String,
    pub kind: ApprovalKind,
    pub title: String,
    pub detail: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub requested_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Trait implemented by the desktop UI approval broker or test mocks.
pub trait ApprovalBroker: Send + Sync {
    /// Prompt the user for approval, resolving `true` only when explicitly approved.
    fn confirm(&self, request: ApprovalInput) -> ApprovalFuture<'_>;

    /// Sign an engine `HmacApprovalStamp.stamp` using the shared per-process approval key.
    fn sign_approval(&self, stamp: &str) -> Option<String>;
}

/// Default fail-closed broker refusing all gated calls (`confirm = async () => false`).
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllApprovalBroker;

impl ApprovalBroker for DenyAllApprovalBroker {
    fn confirm(&self, _request: ApprovalInput) -> ApprovalFuture<'_> {
        Box::pin(async { false })
    }

    fn sign_approval(&self, _stamp: &str) -> Option<String> {
        None
    }
}

struct PendingEntry {
    request: PendingApproval,
    tx: Option<oneshot::Sender<bool>>,
}

struct PendingApprovalGuard<'a> {
    broker: &'a InteractiveApprovalBroker,
    id: String,
}

impl Drop for PendingApprovalGuard<'_> {
    fn drop(&mut self) {
        self.broker.remove_and_broadcast(&self.id);
    }
}

/// Interactive GPUI-compatible approval broker (`electron/main.mjs:283-310, 430-471`).
///
/// Enforces:
/// - max 8 concurrent pending approvals
/// - detail line/length and source length bounds
/// - 120s auto-deny timeout
/// - generation guard (toggling MCP or rotating token invalidates all in-flight approvals and
///   signing)
pub struct InteractiveApprovalBroker {
    generation: AtomicU64,
    ready: AtomicBool,
    shutting_down: AtomicBool,
    approval_key: Mutex<Option<Vec<u8>>>,
    pending: Mutex<HashMap<String, PendingEntry>>,
    changes_tx: broadcast::Sender<Vec<PendingApproval>>,
}

impl fmt::Debug for InteractiveApprovalBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InteractiveApprovalBroker")
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .field("pending_count", &self.pending.lock().len())
            .finish()
    }
}

impl InteractiveApprovalBroker {
    /// Create a new interactive approval broker with an optional HMAC approval signing key.
    #[must_use]
    pub fn new(approval_key: Option<Vec<u8>>) -> Arc<Self> {
        let (changes_tx, _) = broadcast::channel(64);
        Arc::new(Self {
            generation: AtomicU64::new(0),
            ready: AtomicBool::new(true),
            shutting_down: AtomicBool::new(false),
            approval_key: Mutex::new(approval_key),
            pending: Mutex::new(HashMap::new()),
            changes_tx,
        })
    }

    /// Generate a fresh random 32-byte approval key matching `main.mjs:27`.
    #[must_use]
    pub fn generate_approval_key() -> Vec<u8> {
        use std::fmt::Write as _;

        use rand::Rng as _;

        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let mut hex = String::with_capacity(64);
        for b in bytes {
            let _ = write!(hex, "{b:02x}");
        }
        hex.into_bytes()
    }

    /// Replace the HMAC approval signing key used for breakpoint edit approvals.
    pub fn set_approval_key(&self, key: Option<Vec<u8>>) {
        *self.approval_key.lock() = key;
    }

    /// Return a copy of the current HMAC approval signing key, if configured.
    #[must_use]
    pub fn approval_key(&self) -> Option<Vec<u8>> {
        self.approval_key.lock().clone()
    }

    /// Mark whether the UI is ready to surface interactive approval prompts.
    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    /// Mark shutdown state; when `true`, increments generation and denies all pending prompts.
    pub fn set_shutting_down(&self, shutting_down: bool) {
        self.shutting_down.store(shutting_down, Ordering::Release);
        if shutting_down {
            self.bump_generation();
        }
    }

    /// Return the current broker generation counter.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn sorted_pending_snapshot(map: &HashMap<String, PendingEntry>) -> Vec<PendingApproval> {
        let mut items: Vec<PendingApproval> =
            map.values().map(|entry| entry.request.clone()).collect();
        items.sort_by_key(|item| item.requested_at_ms);
        items
    }

    fn sweep_expired_locked(
        map: &mut HashMap<String, PendingEntry>,
        now_ms: i64,
    ) -> Vec<PendingEntry> {
        let expired_ids: Vec<String> = map
            .iter()
            .filter(|(_, entry)| entry.request.expires_at_ms <= now_ms)
            .map(|(id, _)| id.clone())
            .collect();
        let mut expired = Vec::with_capacity(expired_ids.len());
        for id in expired_ids {
            if let Some(entry) = map.remove(&id) {
                expired.push(entry);
            }
        }
        expired
    }

    fn reject_entries(entries: Vec<PendingEntry>) {
        for mut entry in entries {
            if let Some(tx) = entry.tx.take() {
                let _ = tx.send(false);
            }
        }
    }

    fn remove_and_broadcast(&self, id: &str) {
        let removed = {
            let mut map = self.pending.lock();
            let entry = map.remove(id);
            if entry.is_some() {
                let _ = self.changes_tx.send(Self::sorted_pending_snapshot(&map));
            }
            entry
        };
        if let Some(mut entry) = removed
            && let Some(tx) = entry.tx.take()
        {
            let _ = tx.send(false);
        }
    }

    /// Increment generation and reject every currently pending approval (`main.mjs:434-435`).
    pub fn bump_generation(&self) -> u64 {
        let next = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let drained: Vec<PendingEntry> = {
            let mut map = self.pending.lock();
            let entries: Vec<PendingEntry> = map.drain().map(|(_, entry)| entry).collect();
            let _ = self.changes_tx.send(Vec::new());
            entries
        };
        Self::reject_entries(drained);
        next
    }

    /// Subscribe to live `approvals-changed` list snapshots for GPUI `SecurityPrompts`.
    pub fn subscribe(&self) -> broadcast::Receiver<Vec<PendingApproval>> {
        self.changes_tx.subscribe()
    }

    /// Return the current list of pending approvals.
    #[must_use]
    pub fn list_pending(&self) -> Vec<PendingApproval> {
        let map = self.pending.lock();
        Self::sorted_pending_snapshot(&map)
    }

    /// Resolve a pending approval by ID (`resolve-approval` / `approve_mcp`).
    pub fn resolve(&self, id: &str, allow: bool) -> bool {
        let entry_opt = {
            let mut map = self.pending.lock();
            let entry = map.remove(id);
            if entry.is_some() {
                let _ = self.changes_tx.send(Self::sorted_pending_snapshot(&map));
            }
            entry
        };
        let Some(mut entry) = entry_opt else {
            return false;
        };
        if let Some(tx) = entry.tx.take() {
            let _ = tx.send(allow);
        }
        true
    }

    /// Bind this broker to a specific MCP server generation (`main.mjs:440-441`).
    #[must_use]
    pub fn bind_generation(self: &Arc<Self>, generation: u64) -> Arc<GenerationBoundBroker> {
        Arc::new(GenerationBoundBroker {
            inner: Arc::clone(self),
            expected_generation: generation,
        })
    }

    async fn confirm_for_generation(
        &self,
        expected_generation: Option<u64>,
        request: ApprovalInput,
    ) -> bool {
        if self.shutting_down.load(Ordering::Acquire) || !self.ready.load(Ordering::Acquire) {
            return false;
        }
        let current_gen = self.generation.load(Ordering::Acquire);
        if let Some(expected) = expected_generation
            && expected != current_gen
        {
            return false;
        }
        if request.detail.len() > MAX_DETAIL_LINES
            || request
                .detail
                .iter()
                .any(|line| line.encode_utf16().count() > MAX_DETAIL_LINE_CHARS)
        {
            return false;
        }
        if let Some(source) = &request.source
            && source.encode_utf16().count() > MAX_SOURCE_CHARS
        {
            return false;
        }

        let id = Uuid::new_v4().to_string();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let pending_req = PendingApproval {
            id: id.clone(),
            kind: request.kind,
            title: request.title.chars().take(200).collect(),
            detail: request.detail,
            source: request.source,
            requested_at_ms: now_ms,
            expires_at_ms: now_ms + APPROVAL_TIMEOUT_MS,
        };

        let (tx, rx) = oneshot::channel();
        let (inserted, expired) = {
            let mut map = self.pending.lock();
            let expired = Self::sweep_expired_locked(&mut map, now_ms);
            if map.len() >= MAX_PENDING_APPROVALS {
                if !expired.is_empty() {
                    let _ = self.changes_tx.send(Self::sorted_pending_snapshot(&map));
                }
                (false, expired)
            } else {
                map.insert(
                    id.clone(),
                    PendingEntry {
                        request: pending_req,
                        tx: Some(tx),
                    },
                );
                let _ = self.changes_tx.send(Self::sorted_pending_snapshot(&map));
                (true, expired)
            }
        };
        Self::reject_entries(expired);
        if !inserted {
            return false;
        }

        let allowed = {
            let _guard = PendingApprovalGuard {
                broker: self,
                id: id.clone(),
            };
            match tokio::time::timeout(APPROVAL_TIMEOUT, rx).await {
                Ok(Ok(val)) => val,
                _ => false,
            }
        };

        let after_gen = self.generation.load(Ordering::Acquire);
        if let Some(expected) = expected_generation {
            allowed && expected == after_gen
        } else {
            allowed && current_gen == after_gen
        }
    }

    fn sign_for_generation(&self, expected_generation: Option<u64>, stamp: &str) -> Option<String> {
        if let Some(expected) = expected_generation
            && self.generation.load(Ordering::Acquire) != expected
        {
            return None;
        }
        let guard = self.approval_key.lock();
        let key = guard.as_deref()?;
        security::sign_approval_stamp(key, stamp).ok()
    }
}

impl ApprovalBroker for InteractiveApprovalBroker {
    fn confirm(&self, request: ApprovalInput) -> ApprovalFuture<'_> {
        Box::pin(self.confirm_for_generation(None, request))
    }

    fn sign_approval(&self, stamp: &str) -> Option<String> {
        self.sign_for_generation(None, stamp)
    }
}

/// Generation-pinned view over [`InteractiveApprovalBroker`] used by an active MCP listener
/// (`main.mjs:440-441`).
#[derive(Debug)]
pub struct GenerationBoundBroker {
    inner: Arc<InteractiveApprovalBroker>,
    expected_generation: u64,
}

impl ApprovalBroker for GenerationBoundBroker {
    fn confirm(&self, request: ApprovalInput) -> ApprovalFuture<'_> {
        Box::pin(
            self.inner
                .confirm_for_generation(Some(self.expected_generation), request),
        )
    }

    fn sign_approval(&self, stamp: &str) -> Option<String> {
        self.inner
            .sign_for_generation(Some(self.expected_generation), stamp)
    }
}

/// Shared async mutation lock serializing configuration edits across all MCP sessions
/// (`mcp-tools.mjs:8, 108-114`).
#[derive(Debug, Default)]
pub struct MutationLock {
    lock: AsyncMutex<()>,
}

impl MutationLock {
    /// Create a new unlocked [`MutationLock`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            lock: AsyncMutex::new(()),
        }
    }

    /// Acquire the shared mutation lock asynchronously.
    pub async fn acquire(&self) -> AsyncMutexGuard<'_, ()> {
        self.lock.lock().await
    }
}

/// Check whether `pattern` is too broad for AI-initiated TLS unlocking (`mcp-tools.mjs:43-50`).
///
/// AI clients may only unlock named sites such as `api.example.com` or `*.example.com`
/// (with optional valid port `1..=65535`). Broad patterns such as `*`, `*.com`, `*.*`,
/// `api.*`, `*:443`, `*example.com`, `example.com:*`, `*.example.com:0`, and `localhost`
/// are refused.
#[must_use]
pub fn broad_tls_pattern(pattern: &str) -> bool {
    if pattern.contains('*') {
        let Some(caps) = WILDCARD_TLS_RE.captures(pattern) else {
            return true;
        };
        if let Some(port_match) = caps.get(1) {
            let Ok(port) = port_match.as_str().parse::<u32>() else {
                return true;
            };
            if !(1..=65535).contains(&port) {
                return true;
            }
        }
        return false;
    }
    let stripped = TRAILING_PORT_RE.replace(pattern, "");
    let labels: Vec<&str> = stripped.split('.').collect();
    labels.len() < 2
        || labels[labels.len() - 2..]
            .iter()
            .any(|label| label.is_empty() || label.contains('*'))
}

/// Format redirect target `scheme://host:port` (`mcp-tools.mjs:52-55`).
#[must_use]
pub fn redirect_target(scheme: &str, host: &str, port: Option<u16>) -> String {
    let trimmed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
        .to_ascii_lowercase();
    let formatted_host = if trimmed.contains(':') {
        format!("[{trimmed}]")
    } else {
        trimmed
    };
    let effective_port = match port {
        Some(p) if p != 0 => p,
        _ => {
            if scheme == "https" {
                443
            } else {
                80
            }
        }
    };
    format!("{scheme}://{formatted_host}:{effective_port}")
}

/// Build the Map Local fixture body summary JSON shown in approval details (`mcp-tools.mjs:72-83`).
#[must_use]
pub fn fixture_body_summary(body_base64: &str) -> String {
    use std::fmt::Write as _;

    use base64::Engine as _;

    let body = base64::engine::general_purpose::STANDARD
        .decode(body_base64)
        .unwrap_or_default();
    let digest = Sha256::digest(&body);
    let mut sha = String::with_capacity(64);
    for b in digest {
        let _ = write!(sha, "{b:02x}");
    }
    let mut meta = Map::new();
    meta.insert("bytes".to_string(), json!(body.len()));
    meta.insert("sha256".to_string(), Value::String(sha));

    let slice_len = body.len().min(4096);
    let slice = &body[..slice_len];
    let decoded_ok = match std::str::from_utf8(slice) {
        Ok(s) => Some(s),
        Err(err) => {
            // Mirror JS `TextDecoder('utf-8', { fatal: true })
            //     .decode(subarray(0, 4096), { stream: body.length > 4096 })`
            if body.len() > 4096 && err.error_len().is_none() {
                std::str::from_utf8(&slice[..err.valid_up_to()]).ok()
            } else {
                None
            }
        }
    };
    if let Some(text) = decoded_ok
        && !text.contains('\0')
    {
        let preview: String = take_utf16_prefix(text, 1000);
        let preview_truncated = preview.len() < body.len();
        meta.insert("textPreview".to_string(), Value::String(preview));
        meta.insert(
            "previewTruncated".to_string(),
            Value::Bool(preview_truncated),
        );
    }

    serde_json::to_string_pretty(&Value::Object(meta)).unwrap_or_default()
}

fn take_utf16_prefix(s: &str, max_units: usize) -> String {
    let mut units = 0usize;
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let u = ch.len_utf16();
        if units + u > max_units {
            break;
        }
        units += u;
        end = idx + ch.len_utf8();
    }
    s[..end].to_string()
}

/// Return `true` when changing or enabling `rule` requires interactive approval.
#[must_use]
pub fn map_local_needs_approval(rule: &MapLocalRule) -> bool {
    (300..400).contains(&rule.status_code)
        || !rule.body_base64.is_empty()
        || !rule.headers.is_empty()
        || rule.event_delays_ms.as_ref().is_some_and(|d| !d.is_empty())
}

fn map_remote_effect(rule: &MapRemoteRule) -> Value {
    json!({
        "method": rule.method,
        "pattern": rule.pattern,
        "scheme": rule.scheme,
        "host": rule.host,
        "port": rule.port,
        "pathFrom": rule.path_from,
        "pathTo": rule.path_to,
        "keepHost": rule.keep_host,
        "headerOps": rule.header_ops,
    })
}

fn map_local_effect(rule: &MapLocalRule) -> Value {
    json!({
        "method": rule.method,
        "pattern": rule.pattern,
        "statusCode": rule.status_code,
        "headers": rule.headers,
        "bodyBase64": rule.body_base64,
        "fileName": rule.file_name,
        "eventDelaysMs": rule.event_delays_ms,
    })
}

fn rewrite_effect(rule: &RewriteRule) -> Value {
    json!({
        "method": rule.method,
        "pattern": rule.pattern,
        "phase": rule.phase,
        "headerOps": rule.header_ops,
        "statusCode": rule.status_code,
        "bodyFind": rule.body_find,
        "bodyReplace": rule.body_replace,
    })
}

fn changed_enabled<'a, T>(
    before: &'a [T],
    after: &'a [T],
    include: impl Fn(&T) -> bool,
    id_of: impl Fn(&T) -> &str,
    enabled_of: impl Fn(&T) -> bool,
    effect_of: impl Fn(&T) -> Value,
) -> Vec<&'a T> {
    after
        .iter()
        .enumerate()
        .filter(|(index, rule)| {
            if !include(rule) {
                return false;
            }
            let rid = id_of(rule);
            if !enabled_of(rule) {
                let previous = before
                    .iter()
                    .find(|item| include(item) && id_of(item) == rid);
                return previous.is_none_or(|prev| effect_of(prev) != effect_of(rule));
            }
            let prev_idx = before
                .iter()
                .position(|item| include(item) && id_of(item) == rid && enabled_of(item));
            let Some(previous) = prev_idx else {
                return true;
            };
            if effect_of(&before[previous]) != effect_of(rule) {
                return true;
            }
            let prev_prefix: Vec<&str> = before[..previous]
                .iter()
                .filter(|item| include(item) && enabled_of(item))
                .map(|item| id_of(item))
                .collect();
            let next_prefix: Vec<&str> = after[..*index]
                .iter()
                .filter(|item| include(item) && enabled_of(item))
                .map(|item| id_of(item))
                .collect();
            prev_prefix != next_prefix
        })
        .map(|(_, rule)| rule)
        .collect()
}

/// Return Map Remote rules in `after` whose effective redirect behavior changed from `before`.
#[must_use]
pub fn changed_map_remote_rules<'a>(
    before: &'a [MapRemoteRule],
    after: &'a [MapRemoteRule],
) -> Vec<&'a MapRemoteRule> {
    changed_enabled(
        before,
        after,
        |_| true,
        |r| r.id.as_str(),
        |r| r.enabled,
        map_remote_effect,
    )
}

/// Return Map Local rules in `after` that changed from `before` and require interactive approval.
#[must_use]
pub fn changed_map_local_rules<'a>(
    before: &'a [MapLocalRule],
    after: &'a [MapLocalRule],
) -> Vec<&'a MapLocalRule> {
    changed_enabled(
        before,
        after,
        |_| true,
        |r| r.id.as_str(),
        |r| r.enabled,
        map_local_effect,
    )
    .into_iter()
    .filter(|r| map_local_needs_approval(r))
    .collect()
}

/// Return response-phase Rewrite rules in `after` whose effective rewrite behavior changed.
#[must_use]
pub fn changed_response_rewrite_rules<'a>(
    before: &'a [RewriteRule],
    after: &'a [RewriteRule],
) -> Vec<&'a RewriteRule> {
    changed_enabled(
        before,
        after,
        |r| r.phase == "response",
        |r| r.id.as_str(),
        |r| r.enabled,
        rewrite_effect,
    )
}
