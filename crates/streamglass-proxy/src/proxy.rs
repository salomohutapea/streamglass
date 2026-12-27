//! Full HTTP/1.1 + HTTP/2 forward & MITM proxy server (`ProxyRuntime`),
//! LAN guard & live connection tracking, WebSocket upgrade tunneling,
//! large-body streaming previews, Network Conditioner delays/throttling,
//! and wake/settings lifecycle hooks.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use bytes::Bytes;
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri, Version,
};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto as server_auto;
use parking_lot::{Condvar, Mutex, RwLock};
use rustls_pki_types::CertificateDer;
use streamglass_core::lan_guard::{is_lan_client_addr, parse_address};
use streamglass_core::storage::now_epoch_secs;
use streamglass_core::{
    AppAttributionResolver, AppAttributionResult, AppliedRule, BodySide, CaptureAnnotation,
    CaptureRecord, ConfigSnapshot, CoreError, DecodedGateEdit, EngineState, FlowRuleContext,
    GateResolution, HmacApprovalStamp, HttpMessage, LARGE_BODY_PREVIEW_LIMIT, LargeBodyDecision,
    MAX_BODY, MAX_PREVIEW, MAX_RECORDS, PauseAccumulator, PublishedConfig, RequestStageInput,
    RequestStageOutcome, RuleRequest, RuleResponse, SPILL_WRITE_FAILED_WARNING_PREFIX,
    SSL_INTERRUPTION_REASON, ScriptExecutor, SettingsUpdate, SettingsUpdateOutcome, SseDiagnostics,
    TimingBreakdown, TimingInput, UrlParts, ValidatedReplayRequest, WAKE_RESET_REASON,
    build_message_value, compute_timings, decide_response_buffering, execute_request_stage,
    execute_response_headers_stage, execute_response_stage, format_url_parts,
    message_content_encoding, network_for, parse_url_parts, pre_streaming_header_message,
    probe_spill_file, process_user_rules, resolve_spill_path, restore_flow_on_pause,
    user_rules_match, validate_streamed_header_edit, write_body_file,
};
use streamglass_scripts::ScriptSandbox;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, broadcast, mpsc, oneshot, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;

use crate::ca::CertAuthority;
use crate::events::{ProxyEvent, WakeResult};
use crate::gates::{GateManager, SandboxScriptBridge};
use crate::replay::{
    ReplayDispatcher, ReplayJob, ReplayManager, ReplayRequestInput, StartRepeatJobRequest,
};
use crate::spill::BodySpillWriter;
use crate::sse_stream::{
    IncrementalSseDecoder, ProxyBoxBody, RecordWriteQueue, SseStreamContext, cancellable_delay,
    empty_box_body, full_box_body, receiver_to_box_body, send_throttled_bytes,
    spawn_map_local_sse_stream, spawn_sse_forwarding_stream,
};
use crate::tls::{
    TlsAllowlistCache, TlsConfigBuilder, TlsFailureTracker, compile_tls_allowlist,
    is_host_allowlisted, upstream_server_name,
};
use crate::upstream_pool::{UpstreamKey, UpstreamPools, UpstreamSender};
use crate::{ProxyError, SharedProxyState, ring_crypto_provider};

const ANDROID_ALIAS_ANNOTATION: &str =
    "Routed to this Mac (127.0.0.1), preserving the original URL.";
const LARGE_MAP_LOCAL_REASON: &str =
    "Map Local response exceeds body retention limit; bounded preview retained.";
const PAUSED_RESPONSE_REASON: &str =
    "Capture was paused; the complete response body was not retained.";

/// TCP keep-alive idle and probe interval for client and upstream sockets so half-open Wi-Fi
/// and NAT connections are detected instead of leaving requests hanging indefinitely.
const TCP_KEEP_ALIVE_TIME: Duration = Duration::from_secs(30);
const TCP_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// HTTP/2 PING keep-alive cadence and timeout for client and upstream H2 connections.
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// Handshake deadlines so unreachable upstream peers or stalled TLS clients do not stay pending.
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const UPSTREAM_TLS_TIMEOUT: Duration = Duration::from_secs(30);
const CLIENT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

fn configure_tcp_keepalive(stream: &TcpStream) {
    let keepalive = socket2::TcpKeepalive::new().with_time(TCP_KEEP_ALIVE_TIME);
    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "emscripten",
        target_os = "freebsd",
        target_os = "fuchsia",
        target_os = "illumos",
        target_os = "ios",
        target_os = "visionos",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "windows",
        target_os = "cygwin",
        target_os = "nuttx",
    ))]
    let keepalive = keepalive.with_interval(TCP_KEEP_ALIVE_INTERVAL);
    let sock = socket2::SockRef::from(stream);
    let _ = sock.set_tcp_keepalive(&keepalive);
}

/// Callback returning the bound port of Streamglass's phone setup site when it is running.
pub type SetupPortProvider = Arc<dyn Fn() -> Option<u16> + Send + Sync>;

/// Configuration options for [`ProxyRuntime`].
#[derive(Clone)]
pub struct ProxyConfig {
    pub confdir: PathBuf,
    pub extra_upstream_roots: Vec<CertificateDer<'static>>,
    pub app_resolver: Option<Arc<dyn AppAttributionResolver>>,
    pub script_sandbox: Option<Arc<ScriptSandbox>>,
    pub mcp_approval_key: Option<Vec<u8>>,
    pub setup_port_provider: Option<SetupPortProvider>,
}

impl std::fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("confdir", &self.confdir)
            .field("extra_roots", &self.extra_upstream_roots.len())
            .field("has_app_resolver", &self.app_resolver.is_some())
            .finish()
    }
}

impl ProxyConfig {
    pub fn new(confdir: impl Into<PathBuf>) -> Self {
        Self {
            confdir: confdir.into(),
            extra_upstream_roots: Vec::new(),
            app_resolver: None,
            script_sandbox: None,
            mcp_approval_key: None,
            setup_port_provider: None,
        }
    }
}

struct TrackedConnection {
    /// Set once the connection is being served; see [`ConnectionTracker::guard`].
    guard: Weak<ConnDropGuard>,
    cancel: CancellationToken,
    active_flows: Arc<Mutex<HashSet<String>>>,
}

#[derive(Default)]
struct ConnectionTracker {
    connections: Mutex<HashMap<String, TrackedConnection>>,
    active_flow_count: AtomicU64,
}

impl ConnectionTracker {
    fn register(&self, conn_id: &str) -> (CancellationToken, Arc<Mutex<HashSet<String>>>) {
        let cancel = CancellationToken::new();
        let active_flows = Arc::new(Mutex::new(HashSet::new()));
        self.connections.lock().insert(
            conn_id.to_string(),
            TrackedConnection {
                guard: Weak::new(),
                cancel: cancel.clone(),
                active_flows: Arc::clone(&active_flows),
            },
        );
        (cancel, active_flows)
    }

    fn unregister(&self, conn_id: &str) {
        self.connections.lock().remove(conn_id);
    }

    fn attach_guard(&self, conn_id: &str, guard: &Arc<ConnDropGuard>) {
        if let Some(entry) = self.connections.lock().get_mut(conn_id) {
            entry.guard = Arc::downgrade(guard);
        }
    }

    /// Keeps the connection registered while the returned guard is held. A WebSocket outlives the
    /// HTTP exchange that opened it; without this, stopping the proxy or removing a device's
    /// access would no longer find the connection and the socket would stay open.
    fn guard(&self, conn_id: &str) -> Option<Arc<ConnDropGuard>> {
        self.connections.lock().get(conn_id)?.guard.upgrade()
    }

    fn close_ids(&self, ids: &[String]) -> usize {
        let mut closed = 0usize;
        let conns = self.connections.lock();
        for id in ids {
            if let Some(entry) = conns.get(id) {
                entry.cancel.cancel();
                closed += 1;
            }
        }
        closed
    }

    fn close_all(&self) -> usize {
        let conns = self.connections.lock();
        let count = conns.len();
        for entry in conns.values() {
            entry.cancel.cancel();
        }
        count
    }

    fn wake_non_gated(&self, held_record_ids: &HashSet<String>) -> usize {
        let conns = self.connections.lock();
        let mut closed = 0usize;
        for entry in conns.values() {
            if entry.cancel.is_cancelled() {
                continue;
            }
            let flows = entry.active_flows.lock();
            if flows.iter().any(|id| held_record_ids.contains(id)) {
                continue;
            }
            entry.cancel.cancel();
            closed += 1;
        }
        closed
    }

    fn has_active_flows(&self) -> bool {
        self.active_flow_count.load(Ordering::Relaxed) > 0
    }
}

struct ActiveFlowHandle {
    inner: Arc<ProxyInner>,
    conn_flows: Arc<Mutex<HashSet<String>>>,
    flow_id: String,
}

impl ActiveFlowHandle {
    fn enter(
        inner: Arc<ProxyInner>,
        conn_flows: Arc<Mutex<HashSet<String>>>,
        flow_id: &str,
        flow_cancel: CancellationToken,
    ) -> Arc<Self> {
        inner
            .conn_tracker
            .active_flow_count
            .fetch_add(1, Ordering::Relaxed);
        conn_flows.lock().insert(flow_id.to_string());
        inner.register_flow_cancel(flow_id, flow_cancel);
        Arc::new(Self {
            inner,
            conn_flows,
            flow_id: flow_id.to_string(),
        })
    }
}

impl Drop for ActiveFlowHandle {
    fn drop(&mut self) {
        self.conn_flows.lock().remove(&self.flow_id);
        self.inner
            .conn_tracker
            .active_flow_count
            .fetch_sub(1, Ordering::Relaxed);
        self.inner.unregister_flow_cancel(&self.flow_id);
    }
}

struct CancelOnDrop {
    inner: Arc<ProxyInner>,
    flow_id: String,
    flow_cancel: CancellationToken,
    armed: bool,
}

impl CancelOnDrop {
    fn new(inner: Arc<ProxyInner>, flow_id: String, flow_cancel: CancellationToken) -> Self {
        Self {
            inner,
            flow_id,
            flow_cancel,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.flow_cancel.cancel();
            self.inner.cancel_flow(&self.flow_id, "Client disconnected");
        }
    }
}

struct ActiveTunnel {
    record_id: Option<String>,
    host: String,
    port: u16,
    sni: Option<String>,
    resolved_ip: Option<String>,
    is_inspected: bool,
    interrupt_tx: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct ActiveTunnelTracker {
    tunnels: Mutex<HashMap<String, ActiveTunnel>>,
}

impl ActiveTunnelTracker {
    fn insert(&self, conn_id: String, tunnel: ActiveTunnel) {
        self.tunnels.lock().insert(conn_id, tunnel);
    }

    fn remove(&self, conn_id: &str) {
        self.tunnels.lock().remove(conn_id);
    }

    fn interrupt_newly_inspected(
        &self,
        previous_domains: &[String],
        current_domains: &[String],
        state: &SharedProxyState,
        write_queue: &RecordWriteQueue,
    ) -> usize {
        let prev_patterns = compile_tls_allowlist(previous_domains);
        let curr_patterns = compile_tls_allowlist(current_domains);

        let mut interrupted = 0usize;
        let mut to_interrupt = Vec::new();
        {
            let mut guard = self.tunnels.lock();
            let keys: Vec<String> = guard.keys().cloned().collect();
            for conn_id in keys {
                let Some(tunnel) = guard.get_mut(&conn_id) else {
                    continue;
                };
                if tunnel.is_inspected {
                    continue;
                }
                let mut candidates = vec![tunnel.host.as_str()];
                if let Some(ip) = tunnel.resolved_ip.as_deref() {
                    candidates.push(ip);
                }
                if let Some(sni) = tunnel.sni.as_deref() {
                    candidates.push(sni);
                }
                let was_inspected = candidates
                    .iter()
                    .any(|h| is_host_allowlisted(&prev_patterns, h, tunnel.port));
                if was_inspected {
                    continue;
                }
                let now_inspected = candidates
                    .iter()
                    .any(|h| is_host_allowlisted(&curr_patterns, h, tunnel.port));
                if !now_inspected {
                    continue;
                }
                if let Some(tx) = tunnel.interrupt_tx.take() {
                    to_interrupt.push((conn_id.clone(), tunnel.record_id.clone(), tx));
                }
            }
            for (conn_id, _, _) in &to_interrupt {
                guard.remove(conn_id);
            }
        }

        for (_, rec_id_opt, tx) in to_interrupt {
            if let Some(rec_id) = rec_id_opt {
                let mut st = state.lock();
                if let Some(mut rec) = st.records.get(&rec_id).cloned()
                    && rec.error.is_none()
                {
                    rec.state = "interrupted".to_string();
                    rec.interruption_reason = Some(SSL_INTERRUPTION_REASON.to_string());
                    let _ = st.save_record(rec.clone());
                }
                drop(st);
                write_queue.flush_hint_record(&rec_id);
            }
            let _ = tx.send(());
            interrupted += 1;
        }
        interrupted
    }
}

impl RecordWriteQueue {
    fn flush_hint_record(&self, _id: &str) {
        // Direct save already happened in interrupt_newly_inspected; this keeps write queue clean.
    }
}

/// Longest delay added to a reply that may end the connection while attribution is pending.
const REPLY_ATTRIBUTION_HOLD: Duration = Duration::from_millis(500);

/// Response extension marking a reply generated by the proxy instead of an upstream server.
#[derive(Debug, Clone, Copy)]
struct ProxyGeneratedReply;

/// True when the client is likely to close the connection right after this reply.
fn reply_may_end_connection(result: &Result<Response<ProxyBoxBody>, std::io::Error>) -> bool {
    let Ok(response) = result else {
        return true;
    };
    response.extensions().get::<ProxyGeneratedReply>().is_some()
        || response
            .headers()
            .get_all(http::header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|token| token.trim().eq_ignore_ascii_case("close"))
}

/// Hold a reply that may end the connection until client attribution settles.
async fn hold_reply_for_attribution(
    inner: &ProxyInner,
    conn_id: &str,
    result: Result<Response<ProxyBoxBody>, std::io::Error>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    if reply_may_end_connection(&result) {
        inner.attribution.settle_before_reply(conn_id).await;
    }
    result
}

/// Records captured on one connection, oldest first, with constant-time membership checks.
#[derive(Default)]
struct AttributedRecords {
    order: VecDeque<String>,
    seen: HashSet<String>,
}

impl AttributedRecords {
    /// Remember `id`, dropping the oldest entry when the connection already tracks the maximum.
    fn insert(&mut self, id: &str) {
        if self.seen.contains(id) {
            return;
        }
        if self.order.len() >= MAX_RECORDS
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.order.push_back(id.to_string());
        self.seen.insert(id.to_string());
    }

    fn ids(&self) -> Vec<String> {
        self.order.iter().cloned().collect()
    }
}

/// Safe lock-based per-connection OS attribution entry.
struct ConnAttribution {
    result: RwLock<AppAttributionResult>,
    /// Bumped each time `result` is replaced, so a record that read the result before it
    /// changed can tell it needs a backfill.
    generation: AtomicU64,
    android_alias_routed: AtomicBool,
    records: Mutex<AttributedRecords>,
    disconnected: AtomicBool,
    done: Notify,
    finished: AtomicBool,
}

struct AttributionManager {
    resolver: Option<Arc<dyn AppAttributionResolver>>,
    semaphore: Arc<Semaphore>,
    backlog: Arc<Semaphore>,
    entries: RwLock<HashMap<String, Arc<ConnAttribution>>>,
    shutdown_cancel: Mutex<CancellationToken>,
}

impl AttributionManager {
    fn new(resolver: Option<Arc<dyn AppAttributionResolver>>) -> Self {
        Self {
            resolver,
            semaphore: Arc::new(Semaphore::new(16)),
            backlog: Arc::new(Semaphore::new(16 + 64)),
            entries: RwLock::new(HashMap::new()),
            shutdown_cancel: Mutex::new(CancellationToken::new()),
        }
    }

    fn reset_shutdown(&self) {
        let mut guard = self.shutdown_cancel.lock();
        if guard.is_cancelled() {
            *guard = CancellationToken::new();
        }
    }

    fn cancel_all(&self) {
        self.shutdown_cancel.lock().cancel();
        self.entries.write().clear();
    }

    fn start_lookup(
        &self,
        inner: &Arc<ProxyInner>,
        conn_id: &str,
        client_ip: &str,
        client_port: u16,
        proxy_port: u16,
    ) -> Option<Arc<ConnAttribution>> {
        if let Some(existing) = self.entries.read().get(conn_id) {
            return Some(Arc::clone(existing));
        }
        let resolver = self.resolver.as_ref()?.clone();
        if !resolver.can_attribute_client(client_ip) {
            return None;
        }
        let Ok(admission) = Arc::clone(&self.backlog).try_acquire_owned() else {
            tracing::debug!("client attribution queue is full");
            return None;
        };
        let entry = Arc::new(ConnAttribution {
            result: RwLock::new(AppAttributionResult::default()),
            generation: AtomicU64::new(0),
            android_alias_routed: AtomicBool::new(false),
            records: Mutex::new(AttributedRecords::default()),
            disconnected: AtomicBool::new(false),
            done: Notify::new(),
            finished: AtomicBool::new(false),
        });
        {
            let mut map = self.entries.write();
            if map.len() >= MAX_RECORDS
                && let Some(first_key) = map.keys().next().cloned()
            {
                map.remove(&first_key);
            }
            map.insert(conn_id.to_string(), Arc::clone(&entry));
        }

        let entry_bg = Arc::clone(&entry);
        let inner_bg = Arc::clone(inner);
        let conn_id_bg = conn_id.to_string();
        let host = client_ip.to_string();
        let cancel = self.shutdown_cancel.lock().clone();
        let slots = Arc::clone(&self.semaphore);
        tokio::spawn(async move {
            let lookup_fut = async move {
                let Ok(Ok(permit)) =
                    tokio::time::timeout(Duration::from_secs(2), slots.acquire_owned()).await
                else {
                    tracing::debug!("client attribution queue wait expired");
                    return None;
                };
                let worker = tokio::task::spawn_blocking(move || {
                    let _permits = (permit, admission);
                    resolver.resolve_client(&host, client_port, proxy_port)
                });
                match tokio::time::timeout(Duration::from_secs(12), worker).await {
                    Ok(Ok(identity)) => identity,
                    _ => {
                        tracing::debug!("client attribution worker did not complete");
                        None
                    }
                }
            };
            let res = tokio::select! {
                _ = cancel.cancelled() => None,
                r = lookup_fut => r,
            };
            if let Some(mut resolved) = res {
                if resolved.client_is_local != Some(true) {
                    resolved.application = None;
                    resolved.device = Default::default();
                }
                *entry_bg.result.write() = resolved.clone();
                entry_bg.generation.fetch_add(1, Ordering::AcqRel);

                let record_ids = entry_bg.records.lock().ids();
                inner_bg.backfill_attribution(&entry_bg, &resolved, &record_ids);
            }
            entry_bg.finished.store(true, Ordering::Release);
            entry_bg.done.notify_waiters();
            if entry_bg.disconnected.load(Ordering::Acquire) {
                let mut map = inner_bg.attribution.entries.write();
                if let Some(curr) = map.get(&conn_id_bg)
                    && Arc::ptr_eq(curr, &entry_bg)
                {
                    map.remove(&conn_id_bg);
                }
            }
        });

        Some(entry)
    }

    fn get(&self, conn_id: &str) -> Option<Arc<ConnAttribution>> {
        self.entries.read().get(conn_id).map(Arc::clone)
    }

    /// Wait, bounded by [`REPLY_ATTRIBUTION_HOLD`], for a pending lookup on `conn_id`.
    ///
    /// The lookup matches the client's open socket. A client that receives a fast
    /// proxy-generated reply can close that socket before the lookup sees it.
    async fn settle_before_reply(&self, conn_id: &str) {
        let Some(entry) = self.get(conn_id) else {
            return;
        };
        if entry.finished.load(Ordering::Acquire) {
            return;
        }
        let notified = entry.done.notified();
        if entry.finished.load(Ordering::Acquire) {
            return;
        }
        let _ = tokio::time::timeout(REPLY_ATTRIBUTION_HOLD, notified).await;
    }

    fn mark_disconnected(&self, conn_id: &str) {
        let mut map = self.entries.write();
        if let Some(entry) = map.get(conn_id) {
            entry.disconnected.store(true, Ordering::Release);
            if entry.finished.load(Ordering::Acquire) {
                map.remove(conn_id);
            }
        }
    }

    async fn check_android_alias_route(
        &self,
        inner: &Arc<ProxyInner>,
        conn_id: &str,
        client_ip: &str,
        client_port: u16,
        proxy_port: u16,
    ) -> bool {
        let Some(entry) = self.start_lookup(inner, conn_id, client_ip, client_port, proxy_port)
        else {
            return false;
        };
        if !entry.finished.load(Ordering::Acquire) {
            let notified = entry.done.notified();
            if !entry.finished.load(Ordering::Acquire) {
                let _ = tokio::time::timeout(Duration::from_secs(2), notified).await;
            }
        }
        let is_android_emu =
            entry.result.read().device.device_kind.as_deref() == Some("androidEmulator");
        if is_android_emu {
            entry.android_alias_routed.store(true, Ordering::Release);
            let record_ids = entry.records.lock().ids();
            inner.annotate_android_alias(&record_ids);
        }
        is_android_emu
    }
}

struct ListenerHandle {
    addr: SocketAddr,
    shutdown_cancel: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

pub(crate) struct ProxyInner {
    state: SharedProxyState,
    /// Directory under the application data dir holding spilled body and event files.
    bodies_dir: PathBuf,
    /// Lock-free pause switch and rule/tool/scenario snapshots read on every request.
    published: Arc<PublishedConfig>,
    ca: Arc<CertAuthority>,
    tls: TlsConfigBuilder,
    tls_allowlist: TlsAllowlistCache,
    tls_tracker: Arc<TlsFailureTracker>,
    gates: Arc<GateManager>,
    write_queue: RecordWriteQueue,
    conn_tracker: ConnectionTracker,
    tunnel_tracker: ActiveTunnelTracker,
    attribution: AttributionManager,
    replay_manager: Arc<ReplayManager>,
    events_tx: broadcast::Sender<ProxyEvent>,
    listener: tokio::sync::Mutex<Option<ListenerHandle>>,
    running: AtomicBool,
    listen_addr_cache: Mutex<Option<SocketAddr>>,
    flow_cancels: Mutex<HashMap<String, CancellationToken>>,
    upstream_pools: UpstreamPools,
    /// Pending-record saves of flows that were handed to a background thread, by flow id.
    deferred_saves: Mutex<HashMap<String, Arc<DeferredSave>>>,
    /// Number of entries in `deferred_saves`, so the common case (none) skips the map lock.
    deferred_save_count: AtomicUsize,
    /// Optional callback returning Streamglass's active phone setup-site bound port.
    setup_port_provider: RwLock<Option<SetupPortProvider>>,
}

/// Full HTTP/1.1 + HTTP/2 forward & MITM proxy runtime.
#[derive(Clone)]
pub struct ProxyRuntime {
    inner: Arc<ProxyInner>,
}

impl std::fmt::Debug for ProxyRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyRuntime")
            .field("running", &self.is_running())
            .field("listen_addr", &self.listen_addr())
            .finish()
    }
}

impl ProxyRuntime {
    pub fn try_new(
        state: SharedProxyState,
        confdir: impl Into<PathBuf>,
    ) -> Result<Self, ProxyError> {
        Self::with_config(state, ProxyConfig::new(confdir))
    }

    pub fn from_engine(
        engine: EngineState,
        confdir: impl Into<PathBuf>,
    ) -> Result<Self, ProxyError> {
        Self::try_new(Arc::new(Mutex::new(engine)), confdir)
    }

    pub fn with_config(state: SharedProxyState, config: ProxyConfig) -> Result<Self, ProxyError> {
        let _ = ring_crypto_provider();
        let ca = Arc::new(CertAuthority::load_or_generate(&config.confdir)?);
        let tls = TlsConfigBuilder::try_new(config.extra_upstream_roots)?;
        let (events_tx, _) = broadcast::channel(512);
        let sandbox = config
            .script_sandbox
            .unwrap_or_else(|| Arc::new(ScriptSandbox::new()));
        let script_bridge = Arc::new(SandboxScriptBridge::new(sandbox));
        let gates = Arc::new(GateManager::new(
            Arc::clone(&state),
            events_tx.clone(),
            script_bridge,
            config.mcp_approval_key,
        ));
        let write_queue = RecordWriteQueue::spawn(Arc::clone(&state), events_tx.clone());
        let replay_manager = Arc::new(ReplayManager::new(Arc::clone(&state), events_tx.clone()));

        let bodies_dir = state.lock().bodies_dir().to_path_buf();
        let published = Arc::clone(gates.published());
        let inner = Arc::new(ProxyInner {
            state,
            bodies_dir,
            published,
            ca,
            tls,
            tls_allowlist: TlsAllowlistCache::default(),
            tls_tracker: Arc::new(TlsFailureTracker::new()),
            gates,
            write_queue,
            conn_tracker: ConnectionTracker::default(),
            tunnel_tracker: ActiveTunnelTracker::default(),
            attribution: AttributionManager::new(config.app_resolver),
            replay_manager,
            events_tx,
            listener: tokio::sync::Mutex::new(None),
            running: AtomicBool::new(false),
            listen_addr_cache: Mutex::new(None),
            flow_cancels: Mutex::new(HashMap::new()),
            upstream_pools: UpstreamPools::default(),
            deferred_saves: Mutex::new(HashMap::new()),
            deferred_save_count: AtomicUsize::new(0),
            setup_port_provider: RwLock::new(config.setup_port_provider),
        });

        Ok(Self { inner })
    }

    /// Attach or replace the provider that reports Streamglass's active phone setup-site port.
    pub fn set_setup_port_provider(&self, provider: SetupPortProvider) {
        *self.inner.setup_port_provider.write() = Some(provider);
    }

    pub fn state(&self) -> &SharedProxyState {
        &self.inner.state
    }

    pub fn cert_authority(&self) -> &Arc<CertAuthority> {
        &self.inner.ca
    }

    pub fn ca_cert_path(&self) -> &Path {
        self.inner.ca.ca_cert_path()
    }

    pub fn public_ca_pem(&self) -> &str {
        self.inner.ca.public_ca_pem()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ProxyEvent> {
        self.inner.events_tx.subscribe()
    }

    pub fn script_executor(&self) -> Arc<dyn ScriptExecutor> {
        Arc::clone(self.inner.gates.script_bridge()) as Arc<dyn ScriptExecutor>
    }

    pub fn custom_field_runner(&self) -> Arc<dyn streamglass_core::CustomFieldScriptRunner> {
        Arc::clone(self.inner.gates.script_bridge())
            as Arc<dyn streamglass_core::CustomFieldScriptRunner>
    }

    pub fn set_mcp_approval_key(&self, key: Option<Vec<u8>>) {
        self.inner.gates.set_mcp_approval_key(key);
    }

    pub fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::Acquire)
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        *self.inner.listen_addr_cache.lock()
    }

    pub fn has_active_flows(&self) -> bool {
        self.inner.conn_tracker.has_active_flows()
    }

    /// Start the TCP proxy listener using `settings.listen_host` and `settings.proxy_port`.
    pub async fn start(&self) -> Result<SocketAddr, ProxyError> {
        let mut listener_guard = self.inner.listener.lock().await;
        if let Some(existing) = listener_guard.as_ref() {
            return Ok(existing.addr);
        }

        let (enabled, listen_host, proxy_port) = {
            let st = self.inner.state.lock();
            (
                st.settings.proxy_enabled,
                st.settings.listen_host.clone(),
                st.settings.proxy_port,
            )
        };
        if !enabled {
            return Err(ProxyError::NotRunning);
        }

        let bind_addr = format!("{listen_host}:{proxy_port}");
        let tcp_listener = match TcpListener::bind(&bind_addr).await {
            Ok(l) => l,
            Err(err) => {
                let msg = format!(
                    "Could not listen on port {proxy_port}. Another app (for example Proxyman or Charles) is probably using it. Choose a different port in Settings → Proxy."
                );
                {
                    let mut st = self.inner.state.lock();
                    st.proxy_running = false;
                    st.proxy_error = msg.clone();
                    st.changed(None);
                }
                let _ = self.inner.events_tx.send(ProxyEvent::ProxyStatusChanged {
                    running: false,
                    error: msg.clone(),
                });
                return Err(ProxyError::BindFailed {
                    port: proxy_port,
                    message: format!("{msg} ({err})"),
                });
            }
        };

        let local_addr = tcp_listener.local_addr()?;
        self.inner.attribution.reset_shutdown();
        let shutdown_cancel = CancellationToken::new();
        let inner = Arc::clone(&self.inner);
        let cancel_loop = shutdown_cancel.clone();

        let join = tokio::spawn(async move {
            accept_loop(inner, tcp_listener, local_addr.port(), cancel_loop).await;
        });

        *self.inner.listen_addr_cache.lock() = Some(local_addr);
        self.inner.running.store(true, Ordering::Release);
        {
            let mut st = self.inner.state.lock();
            st.proxy_running = true;
            st.proxy_error.clear();
            st.changed(None);
        }
        let _ = self.inner.events_tx.send(ProxyEvent::ProxyStatusChanged {
            running: true,
            error: String::new(),
        });
        let rev = self.inner.state.lock().revision;
        let _ = self
            .inner
            .events_tx
            .send(ProxyEvent::StateChanged { revision: rev });

        *listener_guard = Some(ListenerHandle {
            addr: local_addr,
            shutdown_cancel,
            join,
        });

        Ok(local_addr)
    }

    /// Stop all replay jobs, cancel active flows/gates/connections, and shut down the listener.
    pub async fn stop(&self, reason: Option<&str>) {
        let cancel_reason = reason.unwrap_or("Proxy stopped");
        self.inner
            .replay_manager
            .stop_all_jobs("Proxy stopped; repeated replay cancelled")
            .await;

        let handle = self.inner.listener.lock().await.take();
        if let Some(h) = handle {
            h.shutdown_cancel.cancel();
            self.inner.gates.cancel_all(cancel_reason);
            self.inner.conn_tracker.close_all();
            self.inner.attribution.cancel_all();
            let _ = h.join.await;
        } else {
            self.inner.gates.cancel_all(cancel_reason);
            self.inner.conn_tracker.close_all();
            self.inner.attribution.cancel_all();
        }

        self.inner.drain_deferred_saves().await;
        self.inner.write_queue.flush().await;
        *self.inner.listen_addr_cache.lock() = None;
        self.inner.running.store(false, Ordering::Release);
        {
            let mut st = self.inner.state.lock();
            st.proxy_running = false;
            st.proxy_error.clear();
            st.changed(None);
        }
        let _ = self.inner.events_tx.send(ProxyEvent::ProxyStatusChanged {
            running: false,
            error: String::new(),
        });
    }

    /// Call when the Mac joins another network or a VPN connects or disconnects. Upstream
    /// connections opened before the change may be dead without either side noticing, so new
    /// requests dial again instead of waiting on them. Requests already in progress continue.
    pub fn network_changed(&self) {
        self.inner.upstream_pools.network_changed();
    }

    /// Recover after system wake: restart dead listener or close stale non-gated connections.
    pub async fn wake(&self) -> Result<WakeResult, ProxyError> {
        if !self.inner.state.lock().settings.proxy_enabled {
            return Ok(WakeResult {
                closed_connections: 0,
                restarted_listener: false,
            });
        }

        let needs_restart = {
            let guard = self.inner.listener.lock().await;
            match guard.as_ref() {
                None => true,
                Some(h) => h.join.is_finished(),
            }
        };

        if needs_restart {
            self.stop(Some(WAKE_RESET_REASON)).await;
            self.start().await?;
            return Ok(WakeResult {
                closed_connections: 0,
                restarted_listener: true,
            });
        }

        let held: HashSet<String> = self.inner.gates.pending_record_ids().into_iter().collect();
        let active_flow_ids: Vec<String> = {
            let cancels = self.inner.flow_cancels.lock();
            cancels
                .keys()
                .filter(|id| !held.contains(*id))
                .cloned()
                .collect()
        };
        for flow_id in active_flow_ids {
            self.inner.cancel_flow(&flow_id, WAKE_RESET_REASON);
        }
        let closed_connections = self.inner.conn_tracker.wake_non_gated(&held);

        Ok(WakeResult {
            closed_connections,
            restarted_listener: false,
        })
    }

    /// Apply settings update atomically with rollback if restarting the listener fails (`api.py:166-186`).
    pub async fn apply_settings_update(
        &self,
        update: SettingsUpdate,
    ) -> Result<SettingsUpdateOutcome, CoreError> {
        let start_requested = update.proxy_enabled == Some(true);
        let prev_settings = self.inner.state.lock().settings.clone();
        let outcome = {
            let mut st = self.inner.state.lock();
            st.update_settings(update, self.has_active_flows())?
        };

        if outcome.capture_paused_changed {
            self.inner.gates.sync_pause_state();
        }
        if !outcome.closed_connection_ids.is_empty() {
            self.close_connection_ids(&outcome.closed_connection_ids);
        }
        if outcome.tls_domains_changed {
            self.interrupt_newly_inspected_tunnels(&prev_settings.tls_domains);
        }

        if outcome.listener_changed || outcome.proxy_enabled_changed {
            self.stop(Some("Proxy settings changed")).await;
            if outcome.settings.proxy_enabled
                && let Err(err) = self.start().await
            {
                let err_msg = format!("{err}; previous settings restored.");
                {
                    let mut st = self.inner.state.lock();
                    st.settings = prev_settings;
                    let _ = st.persist_config();
                    st.changed(None);
                }
                if self.inner.state.lock().settings.proxy_enabled {
                    let _ = self.start().await;
                }
                return Err(CoreError::Validation(err_msg));
            }
        } else if start_requested && !self.is_running() {
            // Already enabled but not listening: the port was taken at launch. Try again.
            if let Err(err) = self.start().await {
                let reason = self.inner.state.lock().proxy_error.clone();
                return Err(CoreError::Validation(if reason.is_empty() {
                    err.to_string()
                } else {
                    reason
                }));
            }
        }

        let rev = self.inner.state.lock().revision;
        let _ = self
            .inner
            .events_tx
            .send(ProxyEvent::StateChanged { revision: rev });
        Ok(outcome)
    }

    pub fn notify_pause_changed(&self) {
        self.inner.gates.sync_pause_state();
    }

    pub fn interrupt_newly_inspected_tunnels(&self, previous_domains: &[String]) -> usize {
        let current = self.inner.state.lock().settings.tls_domains.clone();
        self.inner.tunnel_tracker.interrupt_newly_inspected(
            previous_domains,
            &current,
            &self.inner.state,
            &self.inner.write_queue,
        )
    }

    pub fn resolve_gate(&self, token: &str, resolution: GateResolution) -> Result<(), CoreError> {
        self.inner.gates.resolve_gate(token, resolution)
    }

    pub fn compute_gate_approval(
        &self,
        token: &str,
        value: Option<serde_json::Value>,
    ) -> Result<Option<HmacApprovalStamp>, CoreError> {
        self.inner.gates.compute_approval_preview(token, value)
    }

    /// Preview approval after encoding an optional decoded breakpoint edit.
    pub fn compute_gate_approval_with_decoded(
        &self,
        token: &str,
        value: Option<serde_json::Value>,
        decoded: Option<DecodedGateEdit>,
    ) -> Result<Option<HmacApprovalStamp>, CoreError> {
        self.inner
            .gates
            .compute_approval_preview_with_decoded(token, value, decoded)
    }

    pub fn close_connection_ids(&self, conn_ids: &[String]) -> usize {
        self.inner.conn_tracker.close_ids(conn_ids)
    }

    pub fn close_lan_device_connections(&self, addresses: &[String]) -> usize {
        let conn_ids = self
            .inner
            .state
            .lock()
            .lan_guard
            .connections_for_devices(addresses);
        self.inner.conn_tracker.close_ids(&conn_ids)
    }

    pub fn replay_request(&self, input: ReplayRequestInput) -> Result<String, CoreError> {
        let dispatcher: Arc<dyn ReplayDispatcher> =
            Arc::new(InnerDispatcher(Arc::clone(&self.inner)));
        self.inner.replay_manager.replay_single(dispatcher, input)
    }

    pub fn start_repeat_job(&self, req: StartRepeatJobRequest) -> Result<ReplayJob, CoreError> {
        let dispatcher: Arc<dyn ReplayDispatcher> =
            Arc::new(InnerDispatcher(Arc::clone(&self.inner)));
        self.inner.replay_manager.start_repeat_job(dispatcher, req)
    }

    pub async fn cancel_repeat_job(&self, job_id: &str) -> Result<ReplayJob, CoreError> {
        self.inner.replay_manager.cancel_job(job_id).await
    }

    pub fn repeat_job_status(&self, job_id: &str) -> Option<ReplayJob> {
        self.inner.replay_manager.job_status(job_id)
    }

    pub fn list_repeat_jobs(&self) -> Vec<ReplayJob> {
        self.inner.replay_manager.list_jobs()
    }
}

struct InnerDispatcher(Arc<ProxyInner>);

impl ReplayDispatcher for InnerDispatcher {
    fn is_proxy_running(&self) -> bool {
        self.0.running.load(Ordering::Acquire)
    }

    fn dispatch_replay_flow(
        &self,
        flow_id: String,
        req: ValidatedReplayRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Option<u16>, String>> + Send>> {
        let inner = Arc::clone(&self.0);
        Box::pin(async move {
            let mut rule_req = RuleRequest {
                url: req.url,
                method: req.method,
                headers: req.headers,
                body: req.body,
                is_streamed: false,
                body_unavailable: false,
            };
            let parts = parse_url_parts(&rule_req.url).unwrap_or(UrlParts {
                scheme: "http".to_string(),
                host: String::new(),
                port: 80,
                path: "/".to_string(),
            });
            let is_https = parts.scheme.eq_ignore_ascii_case("https");
            let inner_finish = Arc::clone(&inner);
            let flow_id_finish = flow_id.clone();
            let resp = execute_http_flow(
                inner,
                "replay",
                flow_id,
                "127.0.0.1".to_string(),
                0,
                is_https,
                parts,
                &mut rule_req,
                None,
                UploadSource::InRuleRequest,
                cancel.clone(),
                Arc::new(Mutex::new(HashSet::new())),
            )
            .await
            .map_err(|e| e.to_string())?;

            let status = resp.status().as_u16();
            let mut body = resp.into_body();
            while let Some(frame_res) =
                std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
            {
                if cancel.is_cancelled() {
                    break;
                }
                if let Err(err) = frame_res {
                    return Err(err.to_string());
                }
            }
            if inner_finish.has_deferred_save(&flow_id_finish) {
                let _ = tokio::task::spawn_blocking(move || {
                    inner_finish.finish_deferred_save(&flow_id_finish);
                })
                .await;
            }
            Ok(Some(status))
        })
    }

    fn cancel_flow(&self, flow_id: &str, reason: &str) {
        self.0.cancel_flow(flow_id, reason);
    }

    fn flush_writes(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let wq = self.0.write_queue.clone();
        Box::pin(async move {
            wq.flush().await;
        })
    }
}

impl ProxyInner {
    fn active_setup_port(&self) -> Option<u16> {
        self.setup_port_provider
            .read()
            .as_ref()
            .and_then(|provider| provider())
    }

    /// True when retained captures already show decrypted HTTPS traffic for `(client_ip, host)`.
    /// Distinguishes HTTP/2 coalescing or speculative preconnections from post-handshake pinning.
    fn has_decrypted_https_for_host(&self, client_ip: &str, host: &str) -> bool {
        let st = self.state.lock();
        st.records.values().any(|rec| {
            rec.kind == "request"
                && rec.ssl_inspected == Some(true)
                && rec.is_encrypted != Some(true)
                && rec.device == client_ip
                && rec
                    .host
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case(host))
        })
    }

    /// Remove recent unpinned `closed-after-handshake` tunnel records for `(client_ip, host)`
    /// once a sibling connection carries a decrypted HTTPS request (e.g. parallel OkHttp H2 race).
    fn clear_recent_coalesced_tunnels(&self, client_ip: &str, host: &str, now: f64) {
        const COALESCED_WINDOW_SECS: f64 = 5.0;
        let revision = {
            let mut st = self.state.lock();
            let ids: Vec<String> = st
                .records
                .values()
                .filter(|rec| {
                    rec.kind == "tunnel"
                        && !rec.is_kept()
                        && rec.ssl_inspected == Some(true)
                        && rec.device == client_ip
                        && rec
                            .host
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(host))
                        && rec.tls_failure.as_ref().is_some_and(|tf| {
                            tf.likely_cause == "closed-after-handshake"
                                && (now - tf.at).abs() <= COALESCED_WINDOW_SECS
                        })
                })
                .map(|rec| rec.id.clone())
                .collect();
            if ids.is_empty() {
                return;
            }
            for id in &ids {
                let _ = st.delete_records(Some(id), None);
            }
            st.revision
        };
        let _ = self.events_tx.send(ProxyEvent::StateChanged { revision });
    }

    fn cancel_flow(&self, flow_id: &str, reason: &str) {
        if let Some(tok) = self.flow_cancels.lock().get(flow_id) {
            tok.cancel();
        }
        self.gates.cancel_record(flow_id, reason);
        if self.deferred_save_count.load(Ordering::Acquire) > 0 {
            let map = self.deferred_saves.lock();
            if let Some(deferred) = map.get(flow_id) {
                let mut st = deferred.inner.lock();
                if matches!(st.phase, DeferredPhase::AwaitingUpload(_)) {
                    if st.cancel_error.is_none() {
                        st.cancel_error = Some(reason.to_string());
                    }
                    return;
                }
            }
        }
        let saved = self.update_record(flow_id, |rec| {
            if rec.state == "interrupted" {
                return false;
            }
            rec.state = "error".to_string();
            if rec.error.is_none() {
                rec.error = Some(reason.to_string());
            }
            true
        });
        if let Some(update) = saved {
            self.announce(update);
        }
    }

    fn register_flow_cancel(&self, flow_id: &str, token: CancellationToken) {
        self.flow_cancels.lock().insert(flow_id.to_string(), token);
    }

    fn unregister_flow_cancel(&self, flow_id: &str) {
        self.flow_cancels.lock().remove(flow_id);
    }

    /// Lock-free pause switch: `(capture_paused, capture_epoch)`.
    fn pause_and_epoch(&self) -> (bool, u64) {
        self.published.pause_and_epoch()
    }

    /// Rules, traffic tools and scenarios as of now, as a shared snapshot.
    fn config(&self) -> Arc<ConfigSnapshot> {
        self.published.snapshot()
    }

    /// Fill in the client identity of `record` from the connection's attribution entry and
    /// register the record with it. Returns the entry and the identity generation that was read,
    /// so the caller can notice a lookup that finished before the record was saved.
    fn attribute_record(
        &self,
        conn_id: &str,
        record: &mut CaptureRecord,
    ) -> Option<(Arc<ConnAttribution>, u64)> {
        record.application = None;
        record.client_is_local = None;
        record.device_id = None;
        record.device_name = None;
        record.device_kind = None;

        if let Some(entry) = self.attribution.get(conn_id) {
            let generation = entry.generation.load(Ordering::Acquire);
            let val = entry.result.read().clone();
            record.client_is_local = val.client_is_local;
            if val.client_is_local == Some(true) {
                record.application = val.application;
                record.device_id = val.device.device_id;
                record.device_name = val.device.device_name;
                record.device_kind = val.device.device_kind;
            }
            if entry.android_alias_routed.load(Ordering::Acquire)
                && record.host.as_deref() == Some("10.0.2.2")
                && record.annotation.is_none()
            {
                record.annotation = Some(CaptureAnnotation {
                    note: ANDROID_ALIAS_ANNOTATION.to_string(),
                    color: String::new(),
                });
            }
            entry.records.lock().insert(&record.id);
            return Some((entry, generation));
        } else if let Some(resolver) = &self.attribution.resolver
            && !resolver.can_attribute_client(&record.device)
        {
            // LAN clients still need the explicit remote marker for device setup.
            record.client_is_local = Some(false);
        }
        None
    }

    /// Read-modify-write one retained record.
    ///
    /// A record with small bodies is edited, serialized and saved under one engine lock
    /// acquisition: serializing it takes microseconds, and the lock is taken once instead of
    /// twice. A record with large bodies is not serialized under the lock.
    ///
    /// `apply` edits a copy of the stored record and returns whether to save it. The copy is
    /// serialized with no lock held; if the stored record changed meanwhile (another save bumps
    /// its revision), the edit is redone on the current record and serialized under the lock, so
    /// no concurrent update is lost. Returns `None` when the record is gone, `apply` declined, or
    /// the save failed.
    fn update_record(
        &self,
        id: &str,
        mut apply: impl FnMut(&mut CaptureRecord) -> bool,
    ) -> Option<RecordUpdate> {
        self.finish_deferred_save(id);
        self.published.wait_for_write_capacity();
        let (mut rec, seen_rev, persisted_events) = {
            let mut st = self.state.lock();
            let stored = st.records.get(id)?;
            let mut rec = stored.clone();
            let seen_rev = st.record_revs.get(id).copied();
            let persisted_events = st.event_rows.get(id).map_or(0, |(count, _)| *count);
            if is_inline_sized(stored) {
                if !apply(&mut rec) {
                    return None;
                }
                if !is_inline_sized(&rec) {
                    // The edit brought in a large body: serialize it outside the lock.
                    drop(st);
                    return self.save_updated_record(id, rec, seen_rev, persisted_events, apply);
                }
                let state = rec.state.clone();
                return match EngineState::prepare_record_from(rec, persisted_events) {
                    Ok(prepared) => st.save_prepared(prepared).is_ok().then(|| RecordUpdate {
                        id: id.to_string(),
                        state,
                        revision: st.revision,
                    }),
                    Err(_) => Self::resave_fresh(&mut st, id, apply),
                };
            }
            (rec, seen_rev, persisted_events)
        };
        if !apply(&mut rec) {
            return None;
        }
        self.save_updated_record(id, rec, seen_rev, persisted_events, apply)
    }

    /// Serialize the already edited `rec` with no lock held, then save it if the stored record
    /// is still the revision it was copied from; otherwise redo the edit on the current record.
    fn save_updated_record(
        &self,
        id: &str,
        rec: CaptureRecord,
        seen_rev: Option<u64>,
        persisted_events: usize,
        apply: impl FnMut(&mut CaptureRecord) -> bool,
    ) -> Option<RecordUpdate> {
        let state = rec.state.clone();
        let prepared = EngineState::prepare_record_from(rec, persisted_events);

        self.published.wait_for_write_capacity();
        let mut st = self.state.lock();
        if let Ok(prepared) = prepared
            && st.record_revs.get(id).copied() == seen_rev
        {
            return st.save_prepared(prepared).is_ok().then(|| RecordUpdate {
                id: id.to_string(),
                state,
                revision: st.revision,
            });
        }
        Self::resave_fresh(&mut st, id, apply)
    }

    /// Redo the edit on the record as currently stored and save it, serializing under the lock.
    fn resave_fresh(
        st: &mut EngineState,
        id: &str,
        mut apply: impl FnMut(&mut CaptureRecord) -> bool,
    ) -> Option<RecordUpdate> {
        let mut fresh = st.records.get(id)?.clone();
        if !apply(&mut fresh) {
            return None;
        }
        let state = fresh.state.clone();
        st.save_record(fresh).ok()?;
        Some(RecordUpdate {
            id: id.to_string(),
            state,
            revision: st.revision,
        })
    }

    /// Tell subscribers that a saved record changed.
    fn announce(&self, update: RecordUpdate) {
        let _ = self.events_tx.send(ProxyEvent::RecordUpdated {
            id: update.id,
            state: update.state,
        });
        let _ = self.events_tx.send(ProxyEvent::StateChanged {
            revision: update.revision,
        });
    }

    /// [`Self::update_record`] followed by [`Self::announce`].
    fn update_and_announce(&self, id: &str, apply: impl FnMut(&mut CaptureRecord) -> bool) -> bool {
        match self.update_record(id, apply) {
            Some(update) => {
                self.announce(update);
                true
            }
            None => false,
        }
    }

    /// Copy a resolved client identity onto the records saved before the lookup finished.
    fn backfill_attribution(
        &self,
        entry: &ConnAttribution,
        resolved: &AppAttributionResult,
        record_ids: &[String],
    ) {
        if record_ids.is_empty() {
            return;
        }
        let alias_routed = entry.android_alias_routed.load(Ordering::Acquire);
        let mut last_revision = None;
        for id in record_ids {
            let update = self.update_record(id, |rec| {
                rec.client_is_local = resolved.client_is_local;
                rec.application = resolved.application.clone();
                rec.device_id = resolved.device.device_id.clone();
                rec.device_name = resolved.device.device_name.clone();
                rec.device_kind = resolved.device.device_kind.clone();
                if alias_routed
                    && rec.host.as_deref() == Some("10.0.2.2")
                    && rec.annotation.is_none()
                {
                    rec.annotation = Some(CaptureAnnotation {
                        note: ANDROID_ALIAS_ANNOTATION.to_string(),
                        color: String::new(),
                    });
                }
                true
            });
            if let Some(update) = update {
                last_revision = Some(update.revision);
                let _ = self.events_tx.send(ProxyEvent::RecordUpdated {
                    id: update.id,
                    state: update.state,
                });
            }
        }
        if let Some(revision) = last_revision {
            let _ = self.events_tx.send(ProxyEvent::StateChanged { revision });
        }
    }

    /// Add the Android alias note to records already captured for an emulator connection.
    fn annotate_android_alias(&self, record_ids: &[String]) {
        let mut last_revision = None;
        for id in record_ids {
            let update = self.update_record(id, |rec| {
                if rec.host.as_deref() != Some("10.0.2.2") || rec.annotation.is_some() {
                    return false;
                }
                rec.annotation = Some(CaptureAnnotation {
                    note: ANDROID_ALIAS_ANNOTATION.to_string(),
                    color: String::new(),
                });
                true
            });
            if let Some(update) = update {
                last_revision = Some(update.revision);
                let _ = self.events_tx.send(ProxyEvent::RecordUpdated {
                    id: update.id,
                    state: update.state,
                });
            }
        }
        if let Some(revision) = last_revision {
            let _ = self.events_tx.send(ProxyEvent::StateChanged { revision });
        }
    }

    /// True when flow `id` has an active deferred save or completion entry.
    fn has_deferred_save(&self, id: &str) -> bool {
        self.deferred_save_count.load(Ordering::Acquire) > 0
            && self.deferred_saves.lock().contains_key(id)
    }

    /// Register a streaming-tee upload slot for `id` before `send_upstream` starts.
    /// The paired [`TeeUploadBody`] transitions this slot to [`DeferredPhase::QueuedPending`]
    /// on EOF (or on early drop) and spawns the blocking save worker.
    fn register_tee_upload(
        self: &Arc<Self>,
        id: &str,
        pending: DeferredPendingRequest,
    ) -> Arc<DeferredSave> {
        let deferred = Arc::new(DeferredSave::new_awaiting_upload(pending));
        let mut map = self.deferred_saves.lock();
        if map.insert(id.to_string(), Arc::clone(&deferred)).is_none() {
            self.deferred_save_count.fetch_add(1, Ordering::AcqRel);
        }
        deferred
    }

    /// Save a buffered large request's pending record on a background thread.
    fn defer_pending_save(self: &Arc<Self>, id: &str, payload: DeferredUploadPayload) {
        let deferred = Arc::new(DeferredSave::new_pending(payload));
        let id_owned = id.to_string();
        {
            let mut map = self.deferred_saves.lock();
            if map
                .insert(id_owned.clone(), Arc::clone(&deferred))
                .is_none()
            {
                self.deferred_save_count.fetch_add(1, Ordering::AcqRel);
            }
        }
        let inner = Arc::clone(self);
        tokio::task::spawn_blocking(move || deferred.run(&inner, &id_owned));
    }

    /// Defer response completion for `id` off the async response path.
    ///
    /// If `id` already has a pending save (`AwaitingUpload`, `QueuedPending`, or `Running`), the
    /// completion is attached to that [`DeferredSave`] so fast origins fold request and response
    /// into a single `save_attributed_record` call. Otherwise a new background completion job is
    /// spawned and tracked in `deferred_saves` so later updates and shutdown stay ordered.
    fn defer_completion(self: &Arc<Self>, id: &str, completion: PendingCompletion) {
        let mut map = self.deferred_saves.lock();
        if let Some(existing) = map.get(id) {
            let mut st = existing.inner.lock();
            if !matches!(st.phase, DeferredPhase::Done) {
                st.completion = Some(completion);
                return;
            }
        }
        let deferred = Arc::new(DeferredSave::new_completion(completion));
        let id_owned = id.to_string();
        if map
            .insert(id_owned.clone(), Arc::clone(&deferred))
            .is_none()
        {
            self.deferred_save_count.fetch_add(1, Ordering::AcqRel);
        }
        drop(map);
        let inner = Arc::clone(self);
        tokio::task::spawn_blocking(move || deferred.run(&inner, &id_owned));
    }

    /// Make sure any queued or running deferred save/completion for flow `id` has completed.
    fn finish_deferred_save(&self, id: &str) {
        if self.deferred_save_count.load(Ordering::Acquire) == 0 {
            return;
        }
        let deferred = self.deferred_saves.lock().get(id).cloned();
        if let Some(deferred) = deferred {
            deferred.run(self, id);
        }
    }

    /// Drain every pending deferred save/completion before shutting down the proxy.
    async fn drain_deferred_saves(self: &Arc<Self>) {
        for _ in 0..4 {
            if self.deferred_save_count.load(Ordering::Acquire) == 0 {
                return;
            }
            let pending: Vec<(String, Arc<DeferredSave>)> = self
                .deferred_saves
                .lock()
                .iter()
                .map(|(id, d)| (id.clone(), Arc::clone(d)))
                .collect();
            if pending.is_empty() {
                return;
            }
            for (_, deferred) in &pending {
                let notified = deferred.upload_done.notified();
                tokio::pin!(notified);
                let awaiting = {
                    let st = deferred.inner.lock();
                    if matches!(st.phase, DeferredPhase::AwaitingUpload(_)) {
                        notified.as_mut().enable();
                        true
                    } else {
                        false
                    }
                };
                if awaiting {
                    let _ = tokio::time::timeout(Duration::from_millis(500), notified).await;
                }
            }
            let inner = Arc::clone(self);
            let _ = tokio::task::spawn_blocking(move || {
                for (id, deferred) in pending {
                    deferred.run(&inner, &id);
                }
            })
            .await;
        }
    }

    fn save_record_for_connection(&self, conn_id: &str, record: CaptureRecord) {
        self.save_record_with_connection(record, Some(conn_id));
    }

    fn save_record_with_connection(&self, mut record: CaptureRecord, conn_id: Option<&str>) {
        // Attribution only touches the connection's entry, so it needs no engine lock; the record
        // is registered with the entry before it exists in state. A lookup that finishes in
        // between is caught below, after the record is saved.
        let attribution = conn_id.and_then(|conn_id| self.attribute_record(conn_id, &mut record));
        self.save_attributed_record(record, attribution, false);
    }

    /// Save an attributed record. `unsaved` marks a record announced with
    /// [`PublishedConfig::register_unsaved`]: it is skipped when a clear or delete removed it
    /// since, as that removal would have deleted it had it been saved at registration.
    fn save_attributed_record(
        &self,
        record: CaptureRecord,
        attribution: Option<(Arc<ConnAttribution>, u64)>,
        unsaved: bool,
    ) {
        let id = record.id.clone();
        let state = record.state.clone();
        let prepared = EngineState::prepare_record(record);
        self.published.wait_for_write_capacity();
        let revision = {
            let mut guard = self.state.lock();
            let removed = unsaved && self.published.settle_unsaved(&id);
            let Ok(prepared) = prepared else {
                return;
            };
            if removed || guard.save_prepared(prepared).is_err() {
                return;
            }
            guard.revision
        };
        let _ = self.events_tx.send(ProxyEvent::RecordUpdated {
            id: id.clone(),
            state,
        });
        let _ = self.events_tx.send(ProxyEvent::StateChanged { revision });

        if let Some((entry, generation)) = attribution {
            if entry.generation.load(Ordering::Acquire) != generation {
                let resolved = entry.result.read().clone();
                self.backfill_attribution(&entry, &resolved, std::slice::from_ref(&id));
            }
            if entry.android_alias_routed.load(Ordering::Acquire) {
                self.annotate_android_alias(std::slice::from_ref(&id));
            }
        }
    }
}

/// A random (version 4) UUID string for a connection, flow or tunnel id.
///
/// Same distribution as `Uuid::new_v4()`, but the bytes come from the thread-local CSPRNG (seeded
/// from the OS once per thread) instead of a `getentropy` system call per id.
fn new_random_id() -> String {
    use rand::Rng as _;
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

/// Request and response bodies from this size on have their capture work deferred off the
/// forwarding path.
const DEFER_PENDING_SAVE_MIN_BODY: usize = 16 * 1024;

/// Build a retained [`HttpMessage`], spilling raw wire bytes to disk if a buffered compressed body
/// expands past the 8 MiB in-memory decoding cap so zero bytes are lost.
fn build_or_spill_message(
    bodies_dir: &Path,
    flow_id: &str,
    side: BodySide,
    headers: Vec<(String, String)>,
    raw: &[u8],
    is_streamed: bool,
    bypassed: bool,
    request_meta: Option<(&str, &str)>,
    status_code: Option<u16>,
) -> (HttpMessage, Option<String>) {
    let mut msg = build_message_value(headers, Some(raw), is_streamed, request_meta, status_code);
    if bypassed {
        msg.body_unavailable = Some(true);
        msg.body_unavailable_reason = Some(PAUSED_RESPONSE_REASON.to_string());
        return (msg, None);
    }
    if !is_streamed && msg.body_unavailable == Some(true) && !raw.is_empty() {
        match write_body_file(bodies_dir, flow_id, side, raw) {
            Ok(file_name) => {
                let enc = message_content_encoding(&msg.headers);
                let probe = resolve_spill_path(bodies_dir, &file_name)
                    .and_then(|p| probe_spill_file(&p, &enc, LARGE_BODY_PREVIEW_LIMIT));
                msg.body_stored = Some(true);
                msg.body_file = Some(file_name);
                msg.body_unavailable = None;
                msg.body_unavailable_reason = None;
                msg.body_base64.clear();
                msg.body_bytes = Some(raw.len() as u64);
                msg.encoded_size = Some(raw.len() as u64);
                if let Ok(probe) = probe {
                    msg.size = probe.decoded_size;
                    msg.body_preview = Some(probe.preview_text);
                    msg.body_preview_bytes = Some(probe.preview_bytes);
                    msg.body_preview_encoding = Some(probe.preview_encoding);
                }
                return (msg, None);
            }
            Err(err) => {
                let warning = format!(
                    "{SPILL_WRITE_FAILED_WARNING_PREFIX} ({err}); capture contains only a 64 KiB preview."
                );
                msg.body_unavailable_reason = Some(warning.clone());
                return (msg, Some(warning));
            }
        }
    }
    (msg, None)
}

/// Buffered response completion handed off to a background worker (or folded into an in-flight
/// pending save on fast origins).
struct PendingCompletion {
    status_code: u16,
    headers: Vec<(String, String)>,
    body: Bytes,
    is_streamed: bool,
    bypassed: bool,
    timings: Option<TimingBreakdown>,
    applied_rules: Vec<AppliedRule>,
    logs: Vec<serde_json::Value>,
}

impl PendingCompletion {
    fn build_response_message(
        &self,
        bodies_dir: &Path,
        flow_id: &str,
    ) -> (HttpMessage, Option<String>) {
        build_or_spill_message(
            bodies_dir,
            flow_id,
            BodySide::Response,
            self.headers.clone(),
            self.body.as_ref(),
            self.is_streamed,
            self.bypassed,
            None,
            Some(self.status_code),
        )
    }

    fn apply_into_record(
        self,
        rec: &mut CaptureRecord,
        response_msg: HttpMessage,
        warning: Option<String>,
    ) {
        rec.state = "complete".to_string();
        rec.status_code = Some(self.status_code);
        rec.response = Some(response_msg);
        rec.timings = self.timings;
        if let Some(w) = warning {
            rec.capture_warning = Some(w);
        }
        if !self.applied_rules.is_empty() {
            rec.applied_rules = Some(self.applied_rules);
        }
        if !self.logs.is_empty() {
            rec.logs = Some(self.logs);
        }
    }
}

struct DeferredPendingRequest {
    rec: CaptureRecord,
    attribution: Option<(Arc<ConnAttribution>, u64)>,
    url: String,
    method: String,
    headers: Vec<(String, String)>,
}

struct DeferredUploadPayload {
    pending: DeferredPendingRequest,
    body: Bytes,
    is_streamed: bool,
    body_unavailable: bool,
}

enum DeferredPhase {
    /// Streaming-tee upload is still reading request body frames from the client.
    AwaitingUpload(Option<DeferredPendingRequest>),
    /// Pending-record save is queued and ready to run.
    QueuedPending(Option<DeferredUploadPayload>),
    /// Standalone deferred completion is queued (pending record was already saved).
    QueuedCompletion,
    /// A worker thread is actively executing pending save and/or completion.
    Running(std::thread::ThreadId),
    /// All queued work in this entry has finished.
    Done,
}

struct DeferredInner {
    phase: DeferredPhase,
    completion: Option<PendingCompletion>,
    cancel_error: Option<String>,
    /// Captured request body bytes from [`TeeUploadBody`] for rare mid-flight response rules.
    captured_body: Option<Bytes>,
}

/// Deferred pending-record save and/or response completion for one flow.
///
/// Lock ordering: always acquire `ProxyInner::deferred_saves` BEFORE `DeferredSave::inner`.
struct DeferredSave {
    inner: Mutex<DeferredInner>,
    finished: Condvar,
    upload_done: Notify,
}

struct DeferredFinishGuard<'a> {
    deferred: &'a DeferredSave,
    proxy: &'a ProxyInner,
    id: &'a str,
    armed: bool,
}

impl<'a> DeferredFinishGuard<'a> {
    fn new(deferred: &'a DeferredSave, proxy: &'a ProxyInner, id: &'a str) -> Self {
        Self {
            deferred,
            proxy,
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DeferredFinishGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut map = self.proxy.deferred_saves.lock();
        let mut st = self.deferred.inner.lock();
        st.phase = DeferredPhase::Done;
        if map
            .get(self.id)
            .is_some_and(|e| std::ptr::eq(Arc::as_ptr(e), self.deferred))
        {
            map.remove(self.id);
            self.proxy
                .deferred_save_count
                .fetch_sub(1, Ordering::AcqRel);
        }
        drop(st);
        drop(map);
        self.deferred.finished.notify_all();
    }
}

impl DeferredSave {
    fn new_awaiting_upload(pending: DeferredPendingRequest) -> Self {
        Self {
            inner: Mutex::new(DeferredInner {
                phase: DeferredPhase::AwaitingUpload(Some(pending)),
                completion: None,
                cancel_error: None,
                captured_body: None,
            }),
            finished: Condvar::new(),
            upload_done: Notify::new(),
        }
    }

    fn new_pending(payload: DeferredUploadPayload) -> Self {
        Self {
            inner: Mutex::new(DeferredInner {
                phase: DeferredPhase::QueuedPending(Some(payload)),
                completion: None,
                cancel_error: None,
                captured_body: None,
            }),
            finished: Condvar::new(),
            upload_done: Notify::new(),
        }
    }

    fn new_completion(completion: PendingCompletion) -> Self {
        Self {
            inner: Mutex::new(DeferredInner {
                phase: DeferredPhase::QueuedCompletion,
                completion: Some(completion),
                cancel_error: None,
                captured_body: None,
            }),
            finished: Condvar::new(),
            upload_done: Notify::new(),
        }
    }

    /// Wait asynchronously until [`TeeUploadBody`] delivers the upload (if still streaming).
    async fn wait_upload_settled(&self, cancel: &CancellationToken) {
        loop {
            let notified = self.upload_done.notified();
            tokio::pin!(notified);
            {
                let st = self.inner.lock();
                if !matches!(st.phase, DeferredPhase::AwaitingUpload(_)) {
                    return;
                }
                notified.as_mut().enable();
            }
            tokio::select! {
                _ = notified => {}
                _ = cancel.cancelled() => return,
            }
        }
    }

    /// Return the captured request body bytes from a completed streaming-tee upload.
    fn captured_body(&self) -> Option<Bytes> {
        self.inner.lock().captured_body.clone()
    }

    /// Deliver uploaded bytes from [`TeeUploadBody`] and spawn the blocking save worker.
    fn deliver_upload(
        self: &Arc<Self>,
        proxy: &Arc<ProxyInner>,
        id: String,
        body: Bytes,
        is_streamed: bool,
        body_unavailable: bool,
    ) {
        let should_spawn = {
            let mut st = self.inner.lock();
            let DeferredPhase::AwaitingUpload(pending_opt) = &mut st.phase else {
                return;
            };
            let Some(pending) = pending_opt.take() else {
                st.phase = DeferredPhase::Done;
                self.finished.notify_all();
                return;
            };
            if !body_unavailable {
                st.captured_body = Some(body.clone());
            }
            st.phase = DeferredPhase::QueuedPending(Some(DeferredUploadPayload {
                pending,
                body,
                is_streamed,
                body_unavailable,
            }));
            true
        };
        self.upload_done.notify_waiters();
        if should_spawn {
            let deferred = Arc::clone(self);
            let inner = Arc::clone(proxy);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || deferred.run(&inner, &id));
            } else {
                deferred.run(&inner, &id);
            }
        }
    }

    /// Run any queued work if it has not started, otherwise wait until the running thread finishes.
    /// Returns immediately when called by the running thread itself or while still awaiting upload
    /// network I/O (callers that need the upload first await [`Self::wait_upload_settled`]).
    fn run(&self, proxy: &ProxyInner, id: &str) {
        let me = std::thread::current().id();
        let mut st = self.inner.lock();
        loop {
            match &mut st.phase {
                DeferredPhase::Done | DeferredPhase::AwaitingUpload(_) => return,
                DeferredPhase::Running(thread) if *thread == me => return,
                DeferredPhase::Running(_) => self.finished.wait(&mut st),
                DeferredPhase::QueuedPending(payload_opt) => {
                    let Some(payload) = payload_opt.take() else {
                        st.phase = DeferredPhase::Done;
                        self.finished.notify_all();
                        return;
                    };
                    st.phase = DeferredPhase::Running(me);
                    drop(st);
                    self.execute_pending_and_completions(proxy, id, payload);
                    return;
                }
                DeferredPhase::QueuedCompletion => {
                    let completion = st.completion.take();
                    st.phase = DeferredPhase::Running(me);
                    drop(st);
                    self.execute_completion_loop(proxy, id, completion);
                    return;
                }
            }
        }
    }

    fn execute_pending_and_completions(
        &self,
        proxy: &ProxyInner,
        id: &str,
        payload: DeferredUploadPayload,
    ) {
        let mut guard = DeferredFinishGuard::new(self, proxy, id);
        let DeferredUploadPayload {
            mut pending,
            body,
            is_streamed,
            body_unavailable,
        } = payload;

        let (req_msg, req_warn) = if body_unavailable && body.is_empty() {
            (
                build_message_value(
                    pending.headers,
                    None,
                    is_streamed,
                    Some((&pending.url, &pending.method)),
                    None,
                ),
                None,
            )
        } else {
            build_or_spill_message(
                &proxy.bodies_dir,
                id,
                BodySide::Request,
                pending.headers,
                body.as_ref(),
                is_streamed,
                false,
                Some((&pending.url, &pending.method)),
                None,
            )
        };
        pending.rec.request = Some(req_msg);
        if let Some(w) = req_warn {
            pending.rec.capture_warning = Some(w);
        }

        // If response completion already arrived (fast origin), fold it directly into the first
        // save so we avoid a second record clone, payload length recount, and snapshot update.
        let merged_completion = self.inner.lock().completion.take();
        if let Some(completion) = merged_completion {
            let (response_msg, resp_warn) =
                completion.build_response_message(&proxy.bodies_dir, id);
            completion.apply_into_record(&mut pending.rec, response_msg, resp_warn);
            proxy.save_attributed_record(pending.rec, pending.attribution, true);
        } else {
            proxy.save_attributed_record(pending.rec, pending.attribution, true);
        }

        self.drain_remaining_and_finish(proxy, id, &mut guard);
    }

    fn execute_completion_loop(
        &self,
        proxy: &ProxyInner,
        id: &str,
        first_completion: Option<PendingCompletion>,
    ) {
        let mut guard = DeferredFinishGuard::new(self, proxy, id);
        if let Some(completion) = first_completion {
            apply_completion_update(proxy, id, completion);
        }
        self.drain_remaining_and_finish(proxy, id, &mut guard);
    }

    fn drain_remaining_and_finish(
        &self,
        proxy: &ProxyInner,
        id: &str,
        guard: &mut DeferredFinishGuard<'_>,
    ) {
        loop {
            let (next_completion, next_cancel) = {
                let mut map = proxy.deferred_saves.lock();
                let mut st = self.inner.lock();
                if let Some(completion) = st.completion.take() {
                    (Some(completion), None)
                } else if let Some(reason) = st.cancel_error.take() {
                    (None, Some(reason))
                } else {
                    st.phase = DeferredPhase::Done;
                    if map
                        .get(id)
                        .is_some_and(|e| std::ptr::eq(Arc::as_ptr(e), self))
                    {
                        map.remove(id);
                        proxy.deferred_save_count.fetch_sub(1, Ordering::AcqRel);
                    }
                    drop(st);
                    drop(map);
                    guard.disarm();
                    self.finished.notify_all();
                    return;
                }
            };

            if let Some(completion) = next_completion {
                apply_completion_update(proxy, id, completion);
            } else if let Some(reason) = next_cancel {
                let saved = proxy.update_record(id, |rec| {
                    if rec.state == "interrupted" || rec.state == "complete" {
                        return false;
                    }
                    rec.state = "error".to_string();
                    if rec.error.is_none() {
                        rec.error = Some(reason.clone());
                    }
                    true
                });
                if let Some(update) = saved {
                    proxy.announce(update);
                }
            }
        }
    }
}

fn apply_completion_update(proxy: &ProxyInner, id: &str, completion: PendingCompletion) {
    let mut prebuilt = Some(completion.build_response_message(&proxy.bodies_dir, id));
    proxy.update_and_announce(id, |rec| {
        let (msg, warn) = prebuilt
            .take()
            .unwrap_or_else(|| completion.build_response_message(&proxy.bodies_dir, id));
        rec.state = "complete".to_string();
        rec.status_code = Some(completion.status_code);
        rec.response = Some(msg);
        if let Some(w) = warn {
            rec.capture_warning = Some(w);
        }
        rec.timings = completion.timings.clone();
        if !completion.applied_rules.is_empty() {
            rec.applied_rules = Some(completion.applied_rules.clone());
        }
        if !completion.logs.is_empty() {
            rec.logs = Some(completion.logs.clone());
        }
        true
    });
}

struct TeeCapture {
    inner: Arc<ProxyInner>,
    flow_id: String,
    deferred: Arc<DeferredSave>,
}

/// Zero-spawn streaming request body that forwards [`Incoming`] frames directly to hyper's
/// upstream writer while teeing up to [`MAX_BODY`] bytes into a [`DeferredSave`] slot.
struct TeeUploadBody {
    /// Wrapped in a `parking_lot::Mutex` solely so `TeeUploadBody: Sync` for `ProxyBoxBody`;
    /// `poll_frame` uses `get_mut()` with zero locking overhead.
    inner: Mutex<Incoming>,
    expected_len: usize,
    captured: Vec<u8>,
    overflowed: bool,
    delivered: bool,
    capture: Option<TeeCapture>,
}

impl TeeUploadBody {
    fn new(inner: Incoming, expected_len: usize, capture: Option<TeeCapture>) -> Self {
        let cap = if capture.is_some() {
            expected_len.min(MAX_BODY).min(BODY_PREALLOC_MAX)
        } else {
            0
        };
        Self {
            inner: Mutex::new(inner),
            expected_len,
            captured: Vec::with_capacity(cap),
            overflowed: false,
            delivered: false,
            capture,
        }
    }

    fn deliver(&mut self, bytes: Bytes, is_streamed: bool, body_unavailable: bool) {
        if self.delivered {
            return;
        }
        self.delivered = true;
        let Some(capture) = self.capture.take() else {
            return;
        };
        capture.deferred.deliver_upload(
            &capture.inner,
            capture.flow_id,
            bytes,
            is_streamed,
            body_unavailable,
        );
    }

    fn finish_complete(&mut self) {
        if self.delivered {
            return;
        }
        if self.overflowed {
            self.captured.clear();
            self.deliver(Bytes::new(), true, true);
        } else {
            let bytes = Bytes::from(std::mem::take(&mut self.captured));
            self.deliver(bytes, false, false);
        }
    }

    fn finish_aborted(&mut self) {
        if self.delivered {
            return;
        }
        self.captured.clear();
        self.deliver(Bytes::new(), self.overflowed, true);
    }
}

impl Drop for TeeUploadBody {
    fn drop(&mut self) {
        if !self.delivered {
            if !self.overflowed && self.captured.len() == self.expected_len {
                self.finish_complete();
            } else {
                self.finish_aborted();
            }
        }
    }
}

impl Body for TeeUploadBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.as_mut().get_mut();
        let poll = Pin::new(this.inner.get_mut()).poll_frame(cx);
        match poll {
            std::task::Poll::Pending => std::task::Poll::Pending,
            std::task::Poll::Ready(None) => {
                this.finish_complete();
                std::task::Poll::Ready(None)
            }
            std::task::Poll::Ready(Some(Err(err))) => {
                this.finish_aborted();
                std::task::Poll::Ready(Some(Err(std::io::Error::other(err.to_string()))))
            }
            std::task::Poll::Ready(Some(Ok(frame))) => {
                if this.capture.is_some()
                    && !this.overflowed
                    && let Some(data) = frame.data_ref()
                {
                    if this.captured.len().saturating_add(data.len()) <= MAX_BODY {
                        this.captured.extend_from_slice(data);
                    } else {
                        this.overflowed = true;
                        this.captured.clear();
                    }
                }
                let end = this.inner.get_mut().is_end_stream();
                if end || (!this.overflowed && this.captured.len() == this.expected_len) {
                    this.finish_complete();
                }
                std::task::Poll::Ready(Some(Ok(frame)))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.lock().is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.lock().size_hint()
    }
}

/// Request body source passed from [`handle_http_request`] into [`execute_http_flow`] and
/// [`forward_to_upstream`].
enum UploadSource {
    /// Body bytes live in `rule_req.body` (rules active or replay).
    InRuleRequest,
    /// Buffered body on the no-rules path stored once as [`Bytes`] for O(1) sharing between
    /// deferred capture and upstream forwarding.
    SharedBuffered(Bytes),
    /// Body exceeded [`MAX_BODY`]: forward prefix + remaining stream without retaining bytes.
    OverflowStream(Vec<u8>, Incoming),
    /// Streaming-tee upload awaiting registration in [`execute_http_flow`].
    StreamingTee { body: Incoming, expected_len: usize },
    /// Streaming-tee upload already bound to a [`DeferredSave`] slot (or uncaptured passthrough).
    ReadyTee(TeeUploadBody),
}

/// Bodies and events up to which [`ProxyInner::update_record`] serializes under the engine lock.
const INLINE_UPDATE_MAX_BODY_BYTES: usize = 32 * 1024;
const INLINE_UPDATE_MAX_EVENTS: usize = 16;

/// True when serializing `rec` is cheap enough to do while holding the engine lock.
fn is_inline_sized(rec: &CaptureRecord) -> bool {
    let message_bytes = |msg: &Option<HttpMessage>| {
        msg.as_ref().map_or(0, |m| {
            m.body.len() + m.body_base64.len() + m.body_preview.as_ref().map_or(0, String::len)
        })
    };
    rec.events.len() <= INLINE_UPDATE_MAX_EVENTS
        && message_bytes(&rec.request) + message_bytes(&rec.response)
            <= INLINE_UPDATE_MAX_BODY_BYTES
}

/// Result of [`ProxyInner::update_record`].
struct RecordUpdate {
    id: String,
    state: String,
    revision: u64,
}

async fn accept_loop(
    inner: Arc<ProxyInner>,
    listener: TcpListener,
    bound_port: u16,
    shutdown_cancel: CancellationToken,
) {
    loop {
        let accepted = tokio::select! {
            _ = shutdown_cancel.cancelled() => break,
            res = listener.accept() => res,
        };
        let (stream, peer_addr) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(error = %err, "Proxy accept error");
                continue;
            }
        };

        let _ = stream.set_nodelay(true);
        configure_tcp_keepalive(&stream);
        let client_ip = parse_address(&peer_addr.ip().to_string())
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| peer_addr.ip().to_string());
        let client_port = peer_addr.port();

        let (allowed, closed_ids, state_changed, proxy_port, capture_paused) = {
            let mut st = inner.state.lock();
            let EngineState {
                lan_guard,
                settings,
                ..
            } = &mut *st;
            let check = lan_guard.client_connected(settings, &client_ip, now_epoch_secs());
            let port = if settings.proxy_port > 0 {
                settings.proxy_port
            } else {
                bound_port
            };
            let paused = settings.capture_paused;
            let changed = check.state_changed;
            let allowed = check.allowed;
            let closed = check.closed_connection_ids;
            if changed {
                st.changed(None);
            }
            (allowed, closed, changed, port, paused)
        };

        if !closed_ids.is_empty() {
            inner.conn_tracker.close_ids(&closed_ids);
        }
        if state_changed {
            let rev = inner.state.lock().revision;
            let _ = inner
                .events_tx
                .send(ProxyEvent::StateChanged { revision: rev });
        }
        if !allowed {
            drop(stream);
            continue;
        }

        let conn_id = new_random_id();
        let (conn_cancel, conn_flows) = inner.conn_tracker.register(&conn_id);
        inner.upstream_pools.register(&conn_id);
        inner
            .state
            .lock()
            .lan_guard
            .register_connection(&conn_id, &client_ip);

        if !capture_paused {
            inner
                .attribution
                .start_lookup(&inner, &conn_id, &client_ip, client_port, proxy_port);
        }

        let inner_conn = Arc::clone(&inner);
        tokio::spawn(async move {
            serve_client_connection(
                inner_conn,
                conn_id,
                stream,
                client_ip,
                client_port,
                conn_cancel,
                conn_flows,
            )
            .await;
        });
    }
}

struct ConnDropGuard {
    inner: Arc<ProxyInner>,
    conn_id: String,
}

impl Drop for ConnDropGuard {
    fn drop(&mut self) {
        self.inner.conn_tracker.unregister(&self.conn_id);
        self.inner
            .state
            .lock()
            .lan_guard
            .unregister_connection(&self.conn_id);
        self.inner.attribution.mark_disconnected(&self.conn_id);
        self.inner.tunnel_tracker.remove(&self.conn_id);
        self.inner.upstream_pools.unregister(&self.conn_id);
    }
}

async fn serve_client_connection(
    inner: Arc<ProxyInner>,
    conn_id: String,
    stream: TcpStream,
    client_ip: String,
    client_port: u16,
    conn_cancel: CancellationToken,
    conn_flows: Arc<Mutex<HashSet<String>>>,
) {
    let drop_guard = Arc::new(ConnDropGuard {
        inner: Arc::clone(&inner),
        conn_id: conn_id.clone(),
    });
    inner.conn_tracker.attach_guard(&conn_id, &drop_guard);

    let io = TokioIo::new(stream);
    let inner_svc = Arc::clone(&inner);
    let conn_id_svc = conn_id.clone();
    let client_ip_svc = client_ip.clone();
    let cancel_svc = conn_cancel.clone();
    let flows_svc = Arc::clone(&conn_flows);
    let guard_svc = Arc::clone(&drop_guard);

    let service = service_fn(move |req: Request<Incoming>| {
        let inner_req = Arc::clone(&inner_svc);
        let conn_id_req = conn_id_svc.clone();
        let client_ip_req = client_ip_svc.clone();
        let cancel_req = cancel_svc.clone();
        let flows_req = Arc::clone(&flows_svc);
        let guard_req = Arc::clone(&guard_svc);
        async move {
            let result = handle_outer_request(
                Arc::clone(&inner_req),
                conn_id_req.clone(),
                client_ip_req,
                client_port,
                cancel_req,
                flows_req,
                guard_req,
                req,
            )
            .await;
            hold_reply_for_attribution(&inner_req, &conn_id_req, result).await
        }
    });

    let mut builder = server_auto::Builder::new(TokioExecutor::new());
    builder.http1().preserve_header_case(true);
    builder
        .http2()
        .timer(TokioTimer::new())
        .keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
        .keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT);
    let conn = builder.serve_connection_with_upgrades(io, service);
    tokio::pin!(conn);

    tokio::select! {
        _ = conn_cancel.cancelled() => {
            conn.as_mut().graceful_shutdown();
        }
        res = &mut conn => {
            if let Err(err) = res {
                tracing::debug!(conn_id = %conn_id, error = %err, "Client HTTP connection closed");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_outer_request(
    inner: Arc<ProxyInner>,
    conn_id: String,
    client_ip: String,
    client_port: u16,
    conn_cancel: CancellationToken,
    conn_flows: Arc<Mutex<HashSet<String>>>,
    conn_guard: Arc<ConnDropGuard>,
    req: Request<Incoming>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    if req.method() == Method::CONNECT {
        return handle_connect_request(
            inner,
            conn_id,
            client_ip,
            client_port,
            conn_cancel,
            conn_flows,
            conn_guard,
            req,
        )
        .await;
    }

    handle_http_request(
        inner,
        &conn_id,
        client_ip,
        client_port,
        false,
        None,
        None,
        conn_cancel,
        conn_flows,
        req,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_connect_request(
    inner: Arc<ProxyInner>,
    conn_id: String,
    client_ip: String,
    client_port: u16,
    conn_cancel: CancellationToken,
    conn_flows: Arc<Mutex<HashSet<String>>>,
    conn_guard: Arc<ConnDropGuard>,
    mut req: Request<Incoming>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let (host, port) = parse_connect_authority(req.uri()).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Invalid CONNECT authority",
        )
    })?;

    if let Err(reason) = check_lan_flow_async(&inner, &client_ip, &host, port, false).await {
        return Ok(plain_response(StatusCode::FORBIDDEN, &reason));
    }

    let (paused, cached_patterns, tls_domains) = {
        let st = inner.state.lock();
        let cached = inner.tls_allowlist.lookup(&st.settings.tls_domains);
        let domains = cached.is_none().then(|| st.settings.tls_domains.clone());
        (st.settings.capture_paused, cached, domains)
    };
    let patterns = match (cached_patterns, tls_domains) {
        (Some(patterns), _) => patterns,
        (None, domains) => inner.tls_allowlist.compile(domains.unwrap_or_default()),
    };
    let inspect_tls = is_host_allowlisted(&patterns, &host, port);

    let authority = format_authority(&host, port);
    let tunnel_id = if paused {
        None
    } else {
        let id = new_random_id();
        let rec = CaptureRecord {
            id: id.clone(),
            kind: "tunnel".to_string(),
            is_encrypted: Some(true),
            ssl_inspected: Some(false),
            host: Some(host.clone()),
            port: Some(port),
            url: authority.clone(),
            method: "CONNECT".to_string(),
            device: client_ip.clone(),
            started_at: now_epoch_secs(),
            state: "pending".to_string(),
            event_count: 0,
            events: Vec::new(),
            ..Default::default()
        };
        inner.save_record_for_connection(&conn_id, rec);
        Some(id)
    };

    if inspect_tls {
        let upgrade_fut = hyper::upgrade::on(&mut req);
        let inner_mitm = Arc::clone(&inner);
        let conn_id_mitm = conn_id.clone();
        let host_mitm = host.clone();
        let client_ip_mitm = client_ip.clone();
        let tunnel_id_mitm = tunnel_id.clone();

        tokio::spawn(async move {
            let _conn_guard = conn_guard;
            let upgraded = match tokio::select! {
                _ = conn_cancel.cancelled() => {
                    if let Some(tid) = tunnel_id_mitm {
                        inner_mitm.cancel_flow(&tid, "Connection closed");
                    }
                    return;
                }
                res = upgrade_fut => res,
            } {
                Ok(u) => u,
                Err(err) => {
                    tracing::debug!(error = %err, "CONNECT upgrade failed");
                    if let Some(tid) = tunnel_id_mitm {
                        inner_mitm.cancel_flow(&tid, &err.to_string());
                    }
                    return;
                }
            };
            let server_cfg = match inner_mitm.tls.downstream_server_config(
                &inner_mitm.ca,
                &host_mitm,
                vec![b"h2".to_vec(), b"http/1.1".to_vec()],
            ) {
                Ok(cfg) => cfg,
                Err(err) => {
                    if let Some(tid) = tunnel_id_mitm {
                        inner_mitm.cancel_flow(&tid, &err.to_string());
                    }
                    return;
                }
            };

            let acceptor = TlsAcceptor::from(server_cfg);
            let accept_res = tokio::select! {
                _ = conn_cancel.cancelled() => {
                    if let Some(tid) = tunnel_id_mitm {
                        inner_mitm.cancel_flow(&tid, "Connection closed");
                    }
                    return;
                }
                res = tokio::time::timeout(
                    CLIENT_TLS_HANDSHAKE_TIMEOUT,
                    acceptor.accept(TokioIo::new(upgraded)),
                ) => match res {
                    Ok(inner_res) => inner_res,
                    Err(_) => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Client TLS handshake timed out",
                    )),
                },
            };
            let tls_stream = match accept_res {
                Ok(s) => s,
                Err(err) => {
                    let reason = err.to_string();
                    let failure = inner_mitm.tls_tracker.build_failure_info(
                        "client",
                        &reason,
                        &client_ip_mitm,
                        &host_mitm,
                        now_epoch_secs(),
                    );
                    let (paused_now, _) = inner_mitm.pause_and_epoch();
                    if let Some(tid) = tunnel_id_mitm {
                        inner_mitm.update_and_announce(&tid, |rec| {
                            rec.tls_failure = Some(failure.clone());
                            rec.ssl_inspected = Some(true);
                            rec.state = "error".to_string();
                            rec.error = Some(reason.clone());
                            true
                        });
                    } else if !paused_now {
                        let tid = new_random_id();
                        let rec = CaptureRecord {
                            id: tid,
                            kind: "tunnel".to_string(),
                            is_encrypted: Some(true),
                            ssl_inspected: Some(true),
                            host: Some(host_mitm),
                            port: Some(port),
                            url: authority,
                            method: "CONNECT".to_string(),
                            device: client_ip_mitm,
                            started_at: now_epoch_secs(),
                            state: "error".to_string(),
                            error: Some(reason),
                            tls_failure: Some(failure),
                            ..Default::default()
                        };
                        inner_mitm.save_record_for_connection(&conn_id_mitm, rec);
                    }
                    return;
                }
            };

            inner_mitm
                .tls_tracker
                .record_client_success(&client_ip_mitm);
            let requests_seen = Arc::new(AtomicU64::new(0));
            let provisional_tunnel = Arc::new(Mutex::new(tunnel_id_mitm));

            let inner_h = Arc::clone(&inner_mitm);
            let conn_id_h = conn_id_mitm.clone();
            let client_ip_h = client_ip_mitm.clone();
            let host_h = host_mitm.clone();
            let cancel_h = conn_cancel.clone();
            let flows_h = Arc::clone(&conn_flows);
            let seen_h = Arc::clone(&requests_seen);
            let prov_h = Arc::clone(&provisional_tunnel);

            let svc = service_fn(move |inner_req: Request<Incoming>| {
                seen_h.fetch_add(1, Ordering::AcqRel);
                let tid = prov_h.lock().take();
                let inner_r = Arc::clone(&inner_h);
                let cid = conn_id_h.clone();
                let cip = client_ip_h.clone();
                let h = host_h.clone();
                let cancel = cancel_h.clone();
                let flows = Arc::clone(&flows_h);
                async move {
                    let result = handle_http_request(
                        Arc::clone(&inner_r),
                        &cid,
                        cip,
                        client_port,
                        true,
                        Some((h, port)),
                        tid,
                        cancel,
                        flows,
                        inner_req,
                    )
                    .await;
                    hold_reply_for_attribution(&inner_r, &cid, result).await
                }
            });

            let mut builder = server_auto::Builder::new(TokioExecutor::new());
            builder.http1().preserve_header_case(true);
            builder
                .http2()
                .timer(TokioTimer::new())
                .keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
                .keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT);
            let conn = builder.serve_connection_with_upgrades(TokioIo::new(tls_stream), svc);
            tokio::pin!(conn);

            tokio::select! {
                _ = conn_cancel.cancelled() => {
                    conn.as_mut().graceful_shutdown();
                }
                res = &mut conn => {
                    if let Err(err) = res {
                        tracing::debug!(error = %err, "MITM inner TLS HTTP connection ended");
                    }
                }
            }

            if requests_seen.load(Ordering::Acquire) == 0
                && let Some(tid) = provisional_tunnel.lock().take()
            {
                if inner_mitm.has_decrypted_https_for_host(&client_ip_mitm, &host_mitm) {
                    // This device already exchanges decrypted HTTPS requests with this host, so a
                    // zero-request inspected socket is an unused parallel/coalesced connection
                    // (e.g. OkHttp HTTP/2 pooling), not certificate pinning.
                    let deleted_rev = {
                        let mut st = inner_mitm.state.lock();
                        if let Some(mut rec) = st.records.get(&tid).cloned() {
                            if rec.is_kept() {
                                if !matches!(rec.state.as_str(), "error" | "interrupted") {
                                    rec.state = "complete".to_string();
                                    rec.ssl_inspected = Some(true);
                                    let _ = st.save_record(rec);
                                }
                                Some(st.revision)
                            } else {
                                let _ = st.delete_records(Some(&tid), None);
                                Some(st.revision)
                            }
                        } else {
                            None
                        }
                    };
                    if let Some(revision) = deleted_rev {
                        let _ = inner_mitm
                            .events_tx
                            .send(ProxyEvent::StateChanged { revision });
                    }
                } else {
                    inner_mitm.update_and_announce(&tid, |rec| {
                        if matches!(rec.state.as_str(), "error" | "interrupted") {
                            return false;
                        }
                        rec.state = "complete".to_string();
                        rec.ssl_inspected = Some(true);
                        if rec.tls_failure.is_none() {
                            rec.tls_failure = Some(TlsFailureTracker::closed_after_handshake_info(
                                now_epoch_secs(),
                            ));
                        }
                        true
                    });
                }
            }
        });

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .body(empty_box_body())
            .unwrap());
    }

    // Opaque CONNECT tunnel (not allowlisted for SSL inspection)
    let mut tunnel_cancel_on_drop = tunnel_id
        .as_ref()
        .map(|tid| CancelOnDrop::new(Arc::clone(&inner), tid.clone(), conn_cancel.child_token()));
    let (mut upstream_tcp, resolved_ip) =
        match connect_upstream_tcp(&inner, &conn_id, &client_ip, client_port, &host, port).await {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(guard) = tunnel_cancel_on_drop.as_mut() {
                    guard.disarm();
                }
                if let Some(tid) = tunnel_id {
                    inner.cancel_flow(&tid, &err);
                }
                return Ok(plain_response(StatusCode::BAD_GATEWAY, &err));
            }
        };

    if let Some(tid) = &tunnel_id {
        inner.update_and_announce(tid, |rec| {
            if rec.state == "interrupted" {
                return false;
            }
            rec.state = "connected".to_string();
            true
        });
    }

    let (interrupt_tx, mut interrupt_rx) = oneshot::channel::<()>();
    inner.tunnel_tracker.insert(
        conn_id.clone(),
        ActiveTunnel {
            record_id: tunnel_id.clone(),
            host: host.clone(),
            port,
            sni: None,
            resolved_ip: Some(resolved_ip.to_string()),
            is_inspected: false,
            interrupt_tx: Some(interrupt_tx),
        },
    );

    let upgrade_fut = hyper::upgrade::on(&mut req);
    let inner_tunnel = Arc::clone(&inner);
    tokio::spawn(async move {
        let _conn_guard = conn_guard;
        let upgraded = match tokio::select! {
            _ = conn_cancel.cancelled() => {
                inner_tunnel.tunnel_tracker.remove(&_conn_guard.conn_id);
                if let Some(tid) = tunnel_id {
                    inner_tunnel.cancel_flow(&tid, "Connection closed");
                }
                return;
            }
            res = upgrade_fut => res,
        } {
            Ok(u) => u,
            Err(err) => {
                tracing::debug!(error = %err, "Opaque CONNECT upgrade failed");
                inner_tunnel.tunnel_tracker.remove(&_conn_guard.conn_id);
                if let Some(tid) = tunnel_id {
                    inner_tunnel.cancel_flow(&tid, &err.to_string());
                }
                return;
            }
        };
        let mut client_io = TokioIo::new(upgraded);
        let interrupted = tokio::select! {
            _ = conn_cancel.cancelled() => false,
            res = &mut interrupt_rx => res.is_ok(),
            _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream_tcp) => false,
        };
        inner_tunnel.tunnel_tracker.remove(&_conn_guard.conn_id);
        if !interrupted && let Some(tid) = tunnel_id {
            inner_tunnel.update_and_announce(&tid, |rec| {
                if matches!(rec.state.as_str(), "error" | "interrupted") {
                    return false;
                }
                rec.state = "complete".to_string();
                true
            });
        }
    });
    if let Some(guard) = tunnel_cancel_on_drop.as_mut() {
        guard.disarm();
    }

    Ok(Response::builder()
        .status(StatusCode::OK)
        .body(empty_box_body())
        .unwrap())
}

#[allow(clippy::too_many_arguments)]
async fn handle_http_request(
    inner: Arc<ProxyInner>,
    conn_id: &str,
    client_ip: String,
    client_port: u16,
    is_https: bool,
    connect_target: Option<(String, u16)>,
    provisional_tunnel_id: Option<String>,
    conn_cancel: CancellationToken,
    conn_flows: Arc<Mutex<HashSet<String>>>,
    req: Request<Incoming>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    if let Some(tid) = provisional_tunnel_id {
        let mut st = inner.state.lock();
        if let Some(mut rec) = st.records.get(&tid).cloned() {
            if rec.is_pinned() {
                rec.state = "complete".to_string();
                let _ = st.save_record(rec);
            } else {
                let _ = st.delete_records(Some(&tid), None);
            }
        }
    }

    // Reject duplicate Host headers (`test_http2_compat.py:191`)
    if req.headers().get_all(http::header::HOST).iter().count() > 1 {
        return Ok(plain_response(
            StatusCode::BAD_REQUEST,
            "Duplicate Host header",
        ));
    }

    let (url, parts) = match build_normalized_url(&req, is_https, connect_target.as_ref()) {
        Some(pair) => pair,
        None => {
            return Ok(plain_response(
                StatusCode::BAD_REQUEST,
                "Missing Host or absolute URL",
            ));
        }
    };

    if is_https {
        inner.clear_recent_coalesced_tunnels(&client_ip, &parts.host, now_epoch_secs());
    }

    if let Err(reason) =
        check_lan_flow_async(&inner, &client_ip, &parts.host, parts.port, !is_https).await
    {
        return Ok(plain_response(StatusCode::FORBIDDEN, &reason));
    }

    let mut req = req;
    let is_ws = is_websocket_upgrade(&req);
    let client_upgrade = if is_ws {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };

    let method = req.method().as_str().to_string();
    let mut headers = extract_headers(req.headers());
    // An absolute-form request target determines the destination and Host, even when
    // the incoming Host header disagrees. Later Map Remote rules may override it.
    if let (Some(_), Some(authority)) = (req.uri().scheme(), req.uri().authority()) {
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("host"));
        headers.push(("host".to_string(), authority.as_str().to_string()));
    }
    let (_parts_head, body) = req.into_parts();

    let (paused, _) = inner.pause_and_epoch();
    let flow_id = new_random_id();

    if paused {
        let mut rule_req = RuleRequest {
            url,
            method,
            headers,
            body: Vec::new(),
            is_streamed: false,
            body_unavailable: false,
        };
        if is_ws {
            return forward_websocket_upgrade(
                inner,
                conn_id,
                flow_id,
                client_ip,
                client_port,
                &mut rule_req,
                client_upgrade,
                true,
                conn_cancel,
            )
            .await;
        }
        return forward_passthrough_upstream_stream(
            inner,
            conn_id,
            &client_ip,
            client_port,
            &rule_req,
            &parts,
            passthrough_incoming_body(body),
            conn_cancel,
        )
        .await;
    }

    // Check upload cap when Map Local or Block is active (`service.py:981-992`)
    let cfg = inner.config();
    {
        let ctx_tmp = FlowRuleContext::new(&flow_id, &client_ip);
        if let Some((status, msg)) = streamglass_core::check_request_upload_limit(
            &cfg.traffic_tools.map_local_rules,
            &cfg.traffic_tools.block_rules,
            paused,
            &ctx_tmp,
            &method,
            &url,
            &headers,
        ) {
            let expects_continue = headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("expect") && v.to_ascii_lowercase().contains("100-continue")
            });
            let rec = CaptureRecord {
                id: flow_id.clone(),
                kind: "request".to_string(),
                is_encrypted: Some(false),
                ssl_inspected: Some(is_https),
                host: Some(parts.host),
                port: Some(parts.port),
                url: url.clone(),
                method: method.clone(),
                device: client_ip,
                started_at: now_epoch_secs(),
                state: "error".to_string(),
                error: Some(msg.clone()),
                request: Some(HttpMessage {
                    headers,
                    url: Some(url),
                    method: Some(method),
                    body_unavailable: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            };
            inner.save_record_for_connection(conn_id, rec);
            if !expects_continue {
                drain_rejected_body(body).await;
            }
            return Ok(plain_response(
                StatusCode::from_u16(status).unwrap_or(StatusCode::PAYLOAD_TOO_LARGE),
                &msg,
            ));
        }
    }

    let has_transfer_encoding = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
    let known_upload_len = if has_transfer_encoding {
        None
    } else {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
    };

    let use_streaming_tee = !paused
        && !is_ws
        && !cfg.may_change_flows()
        && !cfg.traffic_tools.network.enabled
        && !is_idempotent_method(&method)
        && known_upload_len.is_some_and(|l| (DEFER_PENDING_SAVE_MIN_BODY..=MAX_BODY).contains(&l));

    let (body_vec, overflowed, upload_source) = if use_streaming_tee {
        (
            Vec::new(),
            false,
            UploadSource::StreamingTee {
                body,
                expected_len: known_upload_len.unwrap_or(0),
            },
        )
    } else if known_upload_len.is_some_and(|l| l > MAX_BODY) {
        (
            Vec::new(),
            true,
            UploadSource::OverflowStream(Vec::new(), body),
        )
    } else {
        let (collected, ov, rest) = collect_unknown_length_up_to_cap(body, MAX_BODY).await?;
        if ov {
            // Rules may have changed while the upload was read, so look again.
            let cfg = inner.config();
            let (paused_now, _) = inner.pause_and_epoch();
            let ctx_tmp = FlowRuleContext::new(&flow_id, &client_ip);
            let map_local_active = cfg.traffic_tools.map_local_rules.iter().any(|r| r.enabled);
            let block_needed = streamglass_core::needs_request_buffer(
                &cfg.traffic_tools.block_rules,
                paused_now,
                &ctx_tmp,
                &method,
                &url,
            );
            if map_local_active || block_needed {
                let prefix = if map_local_active {
                    "Map Local"
                } else {
                    "Block rules"
                };
                let msg = format!(
                    "{prefix} require request uploads of at most 8 MiB; no upstream request was sent."
                );
                let rec = CaptureRecord {
                    id: flow_id,
                    kind: "request".to_string(),
                    is_encrypted: Some(false),
                    ssl_inspected: Some(is_https),
                    host: Some(parts.host),
                    port: Some(parts.port),
                    url: url.clone(),
                    method: method.clone(),
                    device: client_ip,
                    started_at: now_epoch_secs(),
                    state: "error".to_string(),
                    error: Some(msg.clone()),
                    request: Some(HttpMessage {
                        headers,
                        url: Some(url),
                        method: Some(method),
                        body_unavailable: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                };
                inner.save_record_for_connection(conn_id, rec);
                drain_rejected_body(rest).await;
                return Ok(plain_response(StatusCode::PAYLOAD_TOO_LARGE, &msg));
            }
            (
                Vec::new(),
                true,
                UploadSource::OverflowStream(collected, rest),
            )
        } else if !cfg.may_change_flows() {
            (
                Vec::new(),
                false,
                UploadSource::SharedBuffered(Bytes::from(collected)),
            )
        } else {
            (collected, false, UploadSource::InRuleRequest)
        }
    };

    let mut rule_req = RuleRequest {
        url,
        method,
        headers,
        body: body_vec,
        is_streamed: overflowed,
        body_unavailable: overflowed,
    };

    execute_http_flow(
        inner,
        conn_id,
        flow_id,
        client_ip,
        client_port,
        is_https,
        parts,
        &mut rule_req,
        client_upgrade,
        upload_source,
        conn_cancel,
        conn_flows,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_http_flow(
    inner: Arc<ProxyInner>,
    conn_id: &str,
    flow_id: String,
    client_ip: String,
    client_port: u16,
    is_https: bool,
    mut parts: UrlParts,
    rule_req: &mut RuleRequest,
    client_upgrade: Option<hyper::upgrade::OnUpgrade>,
    mut upload_source: UploadSource,
    conn_cancel: CancellationToken,
    conn_flows: Arc<Mutex<HashSet<String>>>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let flow_cancel = conn_cancel.child_token();
    let flow_handle = ActiveFlowHandle::enter(
        Arc::clone(&inner),
        conn_flows,
        &flow_id,
        flow_cancel.clone(),
    );
    let mut cancel_on_drop =
        CancelOnDrop::new(Arc::clone(&inner), flow_id.clone(), flow_cancel.clone());

    let started_at = now_epoch_secs();
    let mut timing_input = TimingInput {
        request_start_s: Some(started_at),
        ..Default::default()
    };

    let (_, start_epoch) = inner.pause_and_epoch();
    let mut ctx = FlowRuleContext::new(&flow_id, &client_ip);

    // Network Conditioner initial delayMs (`service.py:993-996`)
    let mut cfg = inner.config();
    if cfg.traffic_tools.network.enabled {
        let (paused_now, epoch_now) = inner.pause_and_epoch();
        let delay_ms = network_for(&cfg.traffic_tools.network, paused_now, &ctx, &parts.host)
            .map(|n| n.delay_ms)
            .unwrap_or(0);
        if delay_ms > 0 && !paused_now {
            let mut pause_rx = inner.gates.subscribe_pause();
            if !cancellable_delay(
                Duration::from_millis(delay_ms as u64),
                &mut pause_rx,
                epoch_now,
                &flow_cancel,
            )
            .await
                && !flow_cancel.is_cancelled()
            {
                ctx.passthrough = true;
            }
            cfg = inner.config();
        }
    }

    if flow_cancel.is_cancelled() {
        cancel_on_drop.disarm();
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "Flow cancelled",
        ));
    }

    // If rules appeared mid-flight after `handle_http_request`, materialize the body before
    // saving the pending record and running the request stage.
    if cfg.may_change_flows() {
        match std::mem::replace(&mut upload_source, UploadSource::InRuleRequest) {
            UploadSource::SharedBuffered(bytes) => {
                rule_req.body = bytes.to_vec();
            }
            UploadSource::StreamingTee { body, .. } => {
                let (collected, ov, rest) =
                    collect_unknown_length_up_to_cap(body, MAX_BODY).await?;
                if ov {
                    rule_req.is_streamed = true;
                    rule_req.body_unavailable = true;
                    upload_source = UploadSource::OverflowStream(collected, rest);
                } else {
                    rule_req.body = collected;
                }
            }
            other => {
                upload_source = other;
            }
        }
    }

    let mut req_body_len = match &upload_source {
        UploadSource::InRuleRequest => rule_req.body.len(),
        UploadSource::SharedBuffered(b) => b.len(),
        UploadSource::OverflowStream(prefix, _) => prefix.len(),
        UploadSource::StreamingTee { expected_len, .. } => *expected_len,
        UploadSource::ReadyTee(tee) => tee.expected_len,
    };

    let mut tee_deferred: Option<Arc<DeferredSave>> = None;
    let mut has_deferred_save = false;

    if !ctx.bypass_rules(inner.pause_and_epoch().0) {
        // The request message (decode, preview, base64) is built once here. A later stage only
        // rebuilds it if a rule actually changed the request.
        let mut rec = CaptureRecord {
            id: flow_id.clone(),
            kind: "request".to_string(),
            is_encrypted: Some(false),
            ssl_inspected: Some(is_https),
            host: Some(parts.host.clone()),
            port: Some(parts.port),
            url: rule_req.url.clone(),
            method: rule_req.method.clone(),
            device: client_ip.clone(),
            started_at,
            state: "pending".to_string(),
            event_count: 0,
            events: Vec::new(),
            request: None,
            ..Default::default()
        };
        match std::mem::replace(&mut upload_source, UploadSource::InRuleRequest) {
            UploadSource::StreamingTee { body, expected_len } => {
                // No rule can touch this upload: register the DeferredSave slot now (with
                // attribution + unsaved tracking) and bind it to `TeeUploadBody` so EOF or drop
                // always settles the record cleanly.
                let attribution = inner.attribute_record(conn_id, &mut rec);
                inner
                    .published
                    .register_unsaved(&flow_id, rec.effective_device());
                let deferred = inner.register_tee_upload(
                    &flow_id,
                    DeferredPendingRequest {
                        rec,
                        attribution,
                        url: rule_req.url.clone(),
                        method: rule_req.method.clone(),
                        headers: rule_req.headers.clone(),
                    },
                );
                let tee = TeeUploadBody::new(
                    body,
                    expected_len,
                    Some(TeeCapture {
                        inner: Arc::clone(&inner),
                        flow_id: flow_id.clone(),
                        deferred: Arc::clone(&deferred),
                    }),
                );
                upload_source = UploadSource::ReadyTee(tee);
                tee_deferred = Some(deferred);
                has_deferred_save = true;
            }
            UploadSource::SharedBuffered(shared) => {
                if !cfg.may_change_flows() && shared.len() >= DEFER_PENDING_SAVE_MIN_BODY {
                    let attribution = inner.attribute_record(conn_id, &mut rec);
                    inner
                        .published
                        .register_unsaved(&flow_id, rec.effective_device());
                    inner.defer_pending_save(
                        &flow_id,
                        DeferredUploadPayload {
                            pending: DeferredPendingRequest {
                                rec,
                                attribution,
                                url: rule_req.url.clone(),
                                method: rule_req.method.clone(),
                                headers: rule_req.headers.clone(),
                            },
                            body: shared.clone(),
                            is_streamed: false,
                            body_unavailable: false,
                        },
                    );
                    has_deferred_save = true;
                } else {
                    rec.request = Some(build_message_value(
                        rule_req.headers.clone(),
                        Some(shared.as_ref()),
                        false,
                        Some((&rule_req.url, &rule_req.method)),
                        None,
                    ));
                    inner.save_record_for_connection(conn_id, rec);
                }
                upload_source = UploadSource::SharedBuffered(shared);
            }
            other => {
                upload_source = other;
                if !cfg.may_change_flows() && rule_req.body.len() >= DEFER_PENDING_SAVE_MIN_BODY {
                    let attribution = inner.attribute_record(conn_id, &mut rec);
                    inner
                        .published
                        .register_unsaved(&flow_id, rec.effective_device());
                    inner.defer_pending_save(
                        &flow_id,
                        DeferredUploadPayload {
                            pending: DeferredPendingRequest {
                                rec,
                                attribution,
                                url: rule_req.url.clone(),
                                method: rule_req.method.clone(),
                                headers: rule_req.headers.clone(),
                            },
                            body: Bytes::copy_from_slice(&rule_req.body),
                            is_streamed: rule_req.is_streamed,
                            body_unavailable: rule_req.body_unavailable,
                        },
                    );
                    has_deferred_save = true;
                } else {
                    rec.request = Some(rule_req.to_http_message());
                    inner.save_record_for_connection(conn_id, rec);
                }
            }
        }
    } else if matches!(upload_source, UploadSource::StreamingTee { .. })
        && let UploadSource::StreamingTee { body, expected_len } =
            std::mem::replace(&mut upload_source, UploadSource::InRuleRequest)
    {
        upload_source = UploadSource::ReadyTee(TeeUploadBody::new(body, expected_len, None));
    }

    let pauses = Arc::new(Mutex::new(PauseAccumulator::default()));
    // Rules may have been edited while the flow waited on a synchronous pending save.
    if !matches!(upload_source, UploadSource::ReadyTee(_)) {
        cfg = inner.config();
    }
    let may_change = !matches!(upload_source, UploadSource::ReadyTee(_)) && cfg.may_change_flows();
    if may_change
        && matches!(upload_source, UploadSource::SharedBuffered(_))
        && let UploadSource::SharedBuffered(bytes) =
            std::mem::replace(&mut upload_source, UploadSource::InRuleRequest)
    {
        rule_req.body = bytes.to_vec();
    }
    // A flow no rule, tool, scenario or breakpoint can touch skips the request stage entirely.
    let mut synthetic_resp: Option<RuleResponse> = None;
    let mut outcome = RequestStageOutcome::ForwardUpstream;
    let mut request_changed = false;
    let orig_url_for_parts = may_change.then(|| rule_req.url.clone());
    if may_change {
        let before_stage = rule_req.clone();
        let (paused_now, _) = inner.pause_and_epoch();
        let used_snap = if cfg.scenarios.is_empty() {
            HashSet::new()
        } else {
            inner.state.lock().scenario_used.clone()
        };
        let used_before = used_snap.len();
        let needs_user_rules = user_rules_match(
            &cfg.rules,
            paused_now,
            &ctx,
            "request",
            &rule_req.method,
            &rule_req.url,
        );

        let (stage_outcome, stage_resp, next_used) = if needs_user_rules {
            // Scripts and breakpoint gates block, so they run off the async workers.
            let gates_clone = Arc::clone(&inner.gates);
            let pauses_clone = Arc::clone(&pauses);
            let cfg_clone = Arc::clone(&cfg);
            let mut req_clone = rule_req.clone();
            let mut ctx_clone = ctx.clone();
            let mut used_clone = used_snap;
            let stage_res = tokio::task::spawn_blocking(move || {
                let mut resp_opt: Option<RuleResponse> = None;
                let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
                let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
                let stage_cfg = RequestStageInput {
                    rules: &cfg_clone.rules,
                    block_rules: &cfg_clone.traffic_tools.block_rules,
                    map_local_rules: &cfg_clone.traffic_tools.map_local_rules,
                    map_remote_rules: &cfg_clone.traffic_tools.map_remote_rules,
                    rewrite_rules: &cfg_clone.traffic_tools.rewrite_rules,
                    scenarios: &cfg_clone.scenarios,
                };
                let outcome = execute_request_stage(
                    &stage_cfg,
                    &mut used_clone,
                    &|| gates_clone.current_pause_and_epoch(),
                    &mut ctx_clone,
                    &mut req_clone,
                    &mut resp_opt,
                    Some(script_exec),
                    Some(&gate_handler),
                );
                outcome.map(|o| (o, ctx_clone, req_clone, resp_opt, used_clone))
            })
            .await;
            match stage_res {
                Ok(Ok((stage_outcome, next_ctx, next_req, stage_resp, next_used))) => {
                    ctx = next_ctx;
                    *rule_req = next_req;
                    (stage_outcome, stage_resp, next_used)
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    cancel_on_drop.disarm();
                    inner.cancel_flow(&flow_id, &msg);
                    return Err(std::io::Error::other(msg));
                }
                Err(join_err) => {
                    let msg = join_err.to_string();
                    cancel_on_drop.disarm();
                    inner.cancel_flow(&flow_id, &msg);
                    return Err(std::io::Error::other(msg));
                }
            }
        } else {
            // Block, Map Local, Map Remote, Rewrite and scenario matching are plain CPU work,
            // so they run in place on the flow's own request and context.
            let mut next_used = used_snap;
            let mut stage_resp: Option<RuleResponse> = None;
            let stage_cfg = RequestStageInput {
                rules: &cfg.rules,
                block_rules: &cfg.traffic_tools.block_rules,
                map_local_rules: &cfg.traffic_tools.map_local_rules,
                map_remote_rules: &cfg.traffic_tools.map_remote_rules,
                rewrite_rules: &cfg.traffic_tools.rewrite_rules,
                scenarios: &cfg.scenarios,
            };
            let stage_outcome = match execute_request_stage(
                &stage_cfg,
                &mut next_used,
                &|| inner.pause_and_epoch(),
                &mut ctx,
                rule_req,
                &mut stage_resp,
                None,
                None,
            ) {
                Ok(o) => o,
                Err(err) => {
                    let msg = err.to_string();
                    cancel_on_drop.disarm();
                    inner.cancel_flow(&flow_id, &msg);
                    return Err(std::io::Error::other(msg));
                }
            };
            (stage_outcome, stage_resp, next_used)
        };

        request_changed = *rule_req != before_stage;
        outcome = stage_outcome;
        synthetic_resp = stage_resp;
        if next_used.len() > used_before {
            inner.state.lock().scenario_used.extend(next_used);
        }
    }

    {
        let (paused_now, epoch_now) = inner.pause_and_epoch();
        if paused_now || epoch_now != start_epoch {
            ctx.passthrough = true;
            if ctx.map_local_id.is_some() {
                restore_flow_on_pause(&mut ctx, rule_req, &mut synthetic_resp);
            }
        }
    }

    if let RequestStageOutcome::CloseConnection(ref reason) = outcome
        && !ctx.passthrough
    {
        inner.update_and_announce(&flow_id, |rec| {
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            true
        });
        cancel_on_drop.disarm();
        inner.cancel_flow(&flow_id, reason);
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            reason.clone(),
        ));
    }

    let forwarded_at_s = now_epoch_secs();
    timing_input.forwarded_at_s = Some(forwarded_at_s);

    if may_change
        && !ctx.bypass_rules(inner.pause_and_epoch().0)
        && (request_changed || !ctx.applied_rules.is_empty() || !ctx.logs.is_empty())
    {
        // Rebuild the request message only if a rule changed the request; the pending record
        // already holds the message of the request as received.
        let changed_msg = request_changed.then(|| rule_req.to_http_message());
        let mut changed_msg = changed_msg;
        inner.update_and_announce(&flow_id, |rec| {
            if request_changed {
                rec.request = Some(match changed_msg.take() {
                    Some(msg) => msg,
                    None => rule_req.to_http_message(),
                });
                rec.url = rule_req.url.clone();
                rec.method = rule_req.method.clone();
            }
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            true
        });
    }

    // Synthetic response (Block respond, Map Local, scenario http-error-once)
    if outcome == RequestStageOutcome::SyntheticResponse
        && !ctx.passthrough
        && let Some(resp) = synthetic_resp.take()
    {
        match handle_synthetic_response(
            &inner,
            &flow_id,
            &mut ctx,
            rule_req,
            resp,
            &pauses,
            start_epoch,
            flow_cancel.clone(),
            Arc::clone(&flow_handle),
        )
        .await
        {
            Ok(Some(http_resp)) => {
                cancel_on_drop.disarm();
                return Ok(http_resp);
            }
            Ok(None) => {
                // Capture paused at local-response gate -> restored original request, fall through to upstream!
            }
            Err(err) => {
                cancel_on_drop.disarm();
                inner.cancel_flow(&flow_id, &err.to_string());
                return Err(err);
            }
        }
    }

    if client_upgrade.is_some() && is_websocket_upgrade_headers(&rule_req.headers) {
        let bypassed_ws = ctx.bypass_rules(inner.pause_and_epoch().0);
        cancel_on_drop.disarm();
        let result = forward_websocket_upgrade(
            Arc::clone(&inner),
            conn_id,
            flow_id.clone(),
            client_ip,
            client_port,
            rule_req,
            client_upgrade,
            bypassed_ws,
            flow_cancel,
        )
        .await;
        if let Err(err) = &result {
            inner.cancel_flow(&flow_id, &err.to_string());
        }
        return result;
    }

    if request_changed {
        req_body_len = rule_req.body.len();
    }
    if orig_url_for_parts
        .as_deref()
        .is_some_and(|orig| orig != rule_req.url)
    {
        parts = parse_url_parts(&rule_req.url).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid request URL")
        })?;
    }

    let res = forward_to_upstream(
        Arc::clone(&inner),
        conn_id,
        &flow_id,
        &client_ip,
        client_port,
        &mut ctx,
        rule_req,
        &parts,
        upload_source,
        tee_deferred,
        has_deferred_save,
        req_body_len,
        &mut timing_input,
        &pauses,
        start_epoch,
        flow_cancel,
        flow_handle,
    )
    .await;
    cancel_on_drop.disarm();
    if let Err(err) = &res {
        inner.cancel_flow(&flow_id, &err.to_string());
    }
    res
}

#[allow(clippy::too_many_arguments)]
async fn handle_synthetic_response(
    inner: &Arc<ProxyInner>,
    flow_id: &str,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    resp: RuleResponse,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Arc<ActiveFlowHandle>,
) -> Result<Option<Response<ProxyBoxBody>>, std::io::Error> {
    let headers_at_s = now_epoch_secs();

    let (paused, _) = inner.pause_and_epoch();
    let cfg = inner.config();

    let mut resp_opt = Some(resp);
    execute_response_headers_stage(
        &cfg.traffic_tools.rewrite_rules,
        paused,
        ctx,
        req,
        &mut resp_opt,
    );
    let Some(mut resp) = resp_opt else {
        return Ok(None);
    };

    let is_sse = resp
        .header("content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if is_sse {
        inner.update_record(flow_id, |rec| {
            rec.is_sse = Some(true);
            true
        });
        let gates_clone = Arc::clone(&inner.gates);
        let pauses_clone = Arc::clone(pauses);
        let req_clone = req.clone();
        let mut ctx_clone = ctx.clone();
        let original_msg = resp.to_http_message();
        let original_val = serde_json::to_value(&original_msg)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let resp_clone = resp.clone();
        let rules_clone = Arc::clone(&cfg.rules);

        let edited = tokio::task::spawn_blocking(move || {
            let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
            let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
            let res = process_user_rules(
                &rules_clone,
                &|| gates_clone.current_pause_and_epoch(),
                &mut ctx_clone,
                "response",
                &req_clone,
                Some(&resp_clone),
                original_val.clone(),
                Some(script_exec),
                Some(&gate_handler),
            );
            res.map(|v| (v, ctx_clone))
        })
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .map_err(|e| std::io::Error::other(e.to_string()))?;

        *ctx = edited.1;
        let (paused_after, epoch_after) = inner.gates.current_pause_and_epoch();
        if ctx.bypass_rules(paused_after) || epoch_after != start_epoch {
            let mut opt = Some(resp);
            restore_flow_on_pause(ctx, req, &mut opt);
            return Ok(None);
        }
        if edited.0 != serde_json::to_value(&original_msg).unwrap_or_default() {
            streamglass_core::apply_message_to_response(&mut resp, &edited.0, true)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
        ctx.response_processed = true;
        if matches!(resp.status_code, 204 | 304) || req.method.eq_ignore_ascii_case("HEAD") {
            return Ok(Some(build_hyper_response(
                resp.status_code,
                &resp.headers,
                empty_box_body(),
            )));
        }

        resp.headers.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("content-encoding") && !k.eq_ignore_ascii_case("content-length")
        });
        let sse_body_bytes = resp.body.take().unwrap_or_default();

        {
            let msg = resp.to_http_message();
            inner.update_and_announce(flow_id, |rec| {
                rec.state = "streaming".to_string();
                rec.is_sse = Some(true);
                rec.status_code = Some(resp.status_code);
                rec.response = Some(msg.clone());
                rec.sse_diagnostics = Some(SseDiagnostics {
                    headers_at: Some(headers_at_s),
                    ..Default::default()
                });
                true
            });
        }

        let stream_body = spawn_map_local_sse_stream(
            sse_body_bytes,
            SseStreamContext {
                state: Arc::clone(&inner.state),
                gates: Arc::clone(&inner.gates),
                write_queue: inner.write_queue.clone(),
                events_tx: inner.events_tx.clone(),
                ctx: ctx.clone(),
                req: req.clone(),
                resp: resp.clone(),
                headers_at_s,
                start_epoch,
                conn_cancel: flow_cancel,
                flow_hold: Some(flow_handle as Arc<dyn std::any::Any + Send + Sync>),
            },
        );
        return Ok(Some(build_hyper_response(
            resp.status_code,
            &resp.headers,
            stream_body,
        )));
    }

    // Large Map Local non-SSE body (> 8 MiB): headers-only rules + bounded 64 KiB preview
    if resp.body.as_ref().is_some_and(|b| b.len() > MAX_BODY) {
        let orig_headers = resp.headers.clone();
        let orig_status = resp.status_code;
        let header_msg = HttpMessage {
            headers: orig_headers.clone(),
            status_code: Some(orig_status),
            body_unavailable: Some(true),
            body_unavailable_reason: Some(
                streamglass_core::large_body::MAP_LOCAL_LARGE_REASON.to_string(),
            ),
            ..Default::default()
        };
        let original_val =
            serde_json::to_value(&header_msg).map_err(|e| std::io::Error::other(e.to_string()))?;
        let gates_clone = Arc::clone(&inner.gates);
        let pauses_clone = Arc::clone(pauses);
        let req_clone = req.clone();
        let resp_clone = resp.clone();
        let mut ctx_clone = ctx.clone();
        let rules_snap = Arc::clone(&cfg.rules);

        let edited = tokio::task::spawn_blocking(move || {
            let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
            let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
            let res = process_user_rules(
                &rules_snap,
                &|| gates_clone.current_pause_and_epoch(),
                &mut ctx_clone,
                "response",
                &req_clone,
                Some(&resp_clone),
                original_val.clone(),
                Some(script_exec),
                Some(&gate_handler),
            );
            res.map(|v| (v, ctx_clone))
        })
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .map_err(|e| std::io::Error::other(e.to_string()))?;

        *ctx = edited.1;
        let (paused_after, epoch_after) = inner.gates.current_pause_and_epoch();
        if ctx.bypass_rules(paused_after) || epoch_after != start_epoch {
            let mut opt = Some(resp);
            restore_flow_on_pause(ctx, req, &mut opt);
            return Ok(None);
        }
        if edited.0 != serde_json::to_value(&header_msg).unwrap_or_default() {
            let candidate_msg: HttpMessage = serde_json::from_value(edited.0.clone())
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            let has_body_edit =
                !candidate_msg.body.is_empty() || !candidate_msg.body_base64.is_empty();
            let edited_status = candidate_msg.status_code.unwrap_or(orig_status);
            validate_streamed_header_edit(
                &orig_headers,
                &candidate_msg.headers,
                edited_status,
                has_body_edit,
            )
            .map_err(|e| std::io::Error::other(e.to_string()))?;
            streamglass_core::apply_message_to_response(&mut resp, &edited.0, true)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
        let raw_bytes = resp.body.take().unwrap_or_default();
        let preview_slice = &raw_bytes[..raw_bytes.len().min(MAX_PREVIEW)];
        let (captured, spill_warning) = match write_body_file(
            &inner.bodies_dir,
            flow_id,
            BodySide::Response,
            &raw_bytes,
        ) {
            Ok(file_name) => {
                let enc = message_content_encoding(&resp.headers);
                let probe = resolve_spill_path(&inner.bodies_dir, &file_name)
                    .and_then(|p| probe_spill_file(&p, &enc, LARGE_BODY_PREVIEW_LIMIT));
                let (preview_text, preview_bytes, preview_encoding, decoded_size) = match probe {
                    Ok(p) => (
                        p.preview_text,
                        p.preview_bytes,
                        p.preview_encoding,
                        p.decoded_size,
                    ),
                    Err(_) => (
                        String::from_utf8_lossy(preview_slice).into_owned(),
                        preview_slice.len() as u64,
                        "raw-utf8".to_string(),
                        None,
                    ),
                };
                (
                    HttpMessage {
                        headers: resp.headers.clone(),
                        status_code: Some(resp.status_code),
                        size: decoded_size,
                        encoded_size: Some(raw_bytes.len() as u64),
                        body_stored: Some(true),
                        body_file: Some(file_name),
                        body_bytes: Some(raw_bytes.len() as u64),
                        body_preview: Some(preview_text),
                        body_preview_bytes: Some(preview_bytes),
                        body_preview_encoding: Some(preview_encoding),
                        ..Default::default()
                    },
                    None,
                )
            }
            Err(err) => {
                let warn = format!(
                    "{SPILL_WRITE_FAILED_WARNING_PREFIX} ({err}); capture contains only a 64 KiB preview."
                );
                (
                    HttpMessage {
                        headers: resp.headers.clone(),
                        status_code: Some(resp.status_code),
                        body_unavailable: Some(true),
                        body_bytes: Some(raw_bytes.len() as u64),
                        body_preview: Some(String::from_utf8_lossy(preview_slice).into_owned()),
                        body_preview_bytes: Some(preview_slice.len() as u64),
                        body_unavailable_reason: Some(LARGE_MAP_LOCAL_REASON.to_string()),
                        ..Default::default()
                    },
                    Some(warn),
                )
            }
        };
        inner.update_and_announce(flow_id, |rec| {
            rec.state = "complete".to_string();
            rec.status_code = Some(resp.status_code);
            rec.response = Some(captured.clone());
            if let Some(w) = &spill_warning {
                rec.capture_warning = Some(w.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            true
        });
        let host = req.host();
        return Ok(Some(build_throttled_response(
            inner,
            ctx,
            &host,
            resp.status_code,
            &resp.headers,
            Bytes::from(raw_bytes),
            start_epoch,
            flow_cancel,
            Some(flow_handle),
        )));
    }

    // Normal buffered synthetic response
    let gates_clone = Arc::clone(&inner.gates);
    let pauses_clone = Arc::clone(pauses);
    let mut ctx_clone = ctx.clone();
    let mut req_clone = req.clone();
    let mut resp_opt = Some(resp);

    let cfg_clone = Arc::clone(&cfg);
    let res = tokio::task::spawn_blocking(move || {
        let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
        let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
        let out = execute_response_stage(
            &cfg_clone.rules,
            &cfg_clone.traffic_tools.rewrite_rules,
            &|| gates_clone.current_pause_and_epoch(),
            &mut ctx_clone,
            &mut req_clone,
            &mut resp_opt,
            Some(script_exec),
            Some(&gate_handler),
        );
        out.map(|()| (ctx_clone, req_clone, resp_opt))
    })
    .await
    .map_err(|e| std::io::Error::other(e.to_string()))?
    .map_err(|e| std::io::Error::other(e.to_string()))?;

    *ctx = res.0;
    *req = res.1;
    let mut opt = res.2;
    let (paused_after, epoch_after) = inner.gates.current_pause_and_epoch();
    if ctx.bypass_rules(paused_after) || epoch_after != start_epoch {
        restore_flow_on_pause(ctx, req, &mut opt);
    }
    let Some(resp) = opt else {
        return Ok(None);
    };

    {
        let msg = resp.to_http_message();
        inner.update_and_announce(flow_id, |rec| {
            rec.state = "complete".to_string();
            rec.status_code = Some(resp.status_code);
            rec.response = Some(msg.clone());
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            true
        });
    }

    let body_bytes = Bytes::from(resp.body.unwrap_or_default());
    let host = req.host();
    Ok(Some(build_throttled_response(
        inner,
        ctx,
        &host,
        resp.status_code,
        &resp.headers,
        body_bytes,
        start_epoch,
        flow_cancel,
        Some(flow_handle),
    )))
}

async fn ensure_request_body_for_rules(
    req: &mut RuleRequest,
    tee_deferred: &Option<Arc<DeferredSave>>,
    shared_req_body: &Option<Bytes>,
    flow_cancel: &CancellationToken,
) {
    if let Some(deferred) = tee_deferred {
        deferred.wait_upload_settled(flow_cancel).await;
        if req.body.is_empty()
            && let Some(bytes) = deferred.captured_body()
        {
            req.body = bytes.to_vec();
        }
    } else if req.body.is_empty()
        && let Some(bytes) = shared_req_body
    {
        req.body = bytes.to_vec();
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_to_upstream(
    inner: Arc<ProxyInner>,
    conn_id: &str,
    flow_id: &str,
    client_ip: &str,
    client_port: u16,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    parts: &UrlParts,
    upload_source: UploadSource,
    tee_deferred: Option<Arc<DeferredSave>>,
    has_deferred_save: bool,
    req_body_len: usize,
    timing_input: &mut TimingInput,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Arc<ActiveFlowHandle>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let (paused_up, epoch_up) = inner.pause_and_epoch();
    let cfg_up = inner.config();
    let upload_kbps = if cfg_up.traffic_tools.network.enabled {
        network_for(&cfg_up.traffic_tools.network, paused_up, ctx, &parts.host)
            .map(|n| n.upload_kbps)
            .unwrap_or(0)
    } else {
        0
    };
    if paused_up || epoch_up != start_epoch {
        ctx.passthrough = true;
    }
    let bypassed_upload = ctx.bypass_rules(paused_up);

    let mut upload_spill_done: Option<watch::Receiver<bool>> = None;
    let (upload_bytes, shared_req_body, req_body, can_retry_buffered) = match upload_source {
        UploadSource::InRuleRequest => {
            // One copy of the buffered upload serves the first send and any retry (clones share it).
            let b = Bytes::copy_from_slice(&req.body);
            let body = build_upload_body(
                b.clone(),
                upload_kbps,
                bypassed_upload,
                &inner,
                start_epoch,
                flow_cancel.clone(),
            );
            (b, None, body, true)
        }
        UploadSource::SharedBuffered(b) => {
            let body = build_upload_body(
                b.clone(),
                upload_kbps,
                bypassed_upload,
                &inner,
                start_epoch,
                flow_cancel.clone(),
            );
            (b.clone(), Some(b), body, true)
        }
        UploadSource::OverflowStream(prefix, rest) => {
            let spill = if !bypassed_upload {
                let (done_tx, done_rx) = watch::channel(false);
                upload_spill_done = Some(done_rx);
                Some(UploadSpillTask {
                    inner: Arc::clone(&inner),
                    flow_id: flow_id.to_string(),
                    url: req.url.clone(),
                    method: req.method.clone(),
                    headers: req.headers.clone(),
                    writer: BodySpillWriter::start(
                        inner.bodies_dir.clone(),
                        flow_id,
                        BodySide::Request,
                        &req.headers,
                    ),
                    done_tx,
                })
            } else {
                None
            };
            let body = build_streamed_upload_body(
                prefix,
                rest,
                upload_kbps,
                bypassed_upload,
                inner.gates.subscribe_pause(),
                start_epoch,
                flow_cancel.clone(),
                spill,
            );
            (Bytes::new(), None, body, false)
        }
        UploadSource::StreamingTee { body, expected_len } => {
            let tee = TeeUploadBody::new(body, expected_len, None);
            (
                Bytes::new(),
                None,
                http_body_util::BodyExt::boxed(tee),
                false,
            )
        }
        UploadSource::ReadyTee(tee) => (
            Bytes::new(),
            None,
            http_body_util::BodyExt::boxed(tee),
            false,
        ),
    };
    // A buffered body can be rebuilt, so an idempotent request that lands on a keep-alive
    // connection the server has just closed is retried once on a fresh connection.
    let rebuild_body = || {
        build_upload_body(
            upload_bytes.clone(),
            upload_kbps,
            bypassed_upload,
            &inner,
            start_epoch,
            flow_cancel.clone(),
        )
    };
    let retry_body: Option<&(dyn Fn() -> ProxyBoxBody + Sync)> = (can_retry_buffered
        && is_idempotent_method(&req.method))
    .then_some(&rebuild_body as &(dyn Fn() -> ProxyBoxBody + Sync));

    let upstream_resp = match send_upstream(
        &inner,
        conn_id,
        client_ip,
        client_port,
        req,
        parts,
        req_body,
        retry_body,
        Some(&mut *timing_input),
    )
    .await
    {
        Ok(resp) => resp,
        Err(UpstreamFailure::Build(err)) => return Err(err),
        Err(UpstreamFailure::Tls(reason)) => {
            let failure = inner.tls_tracker.build_failure_info(
                "server",
                &reason,
                client_ip,
                &parts.host,
                now_epoch_secs(),
            );
            inner.update_record(flow_id, |rec| {
                rec.tls_failure = Some(failure.clone());
                true
            });
            inner.cancel_flow(flow_id, &reason);
            return Ok(plain_response(StatusCode::BAD_GATEWAY, &reason));
        }
        Err(UpstreamFailure::Connect(msg) | UpstreamFailure::Request(msg)) => {
            inner.cancel_flow(flow_id, &msg);
            return Ok(plain_response(StatusCode::BAD_GATEWAY, &msg));
        }
    };

    let headers_at_s = now_epoch_secs();
    timing_input.response_headers_s = Some(headers_at_s);

    let (resp_parts, upstream_body) = upstream_resp.into_parts();
    let mut rule_resp = RuleResponse {
        status_code: resp_parts.status.as_u16(),
        headers: extract_headers(&resp_parts.headers),
        body: None,
        is_streamed: false,
    };

    let (paused_hdr, _) = inner.pause_and_epoch();
    let cfg = inner.config();

    let mut resp_opt = Some(rule_resp);
    execute_response_headers_stage(
        &cfg.traffic_tools.rewrite_rules,
        paused_hdr,
        ctx,
        req,
        &mut resp_opt,
    );
    rule_resp = resp_opt.unwrap();

    let (paused_now, epoch_now) = inner.pause_and_epoch();
    if paused_now || epoch_now != start_epoch {
        ctx.passthrough = true;
    }
    if ctx.bypass_rules(paused_now) {
        ctx.response_processed = true;
        if let Some(ref deferred) = tee_deferred {
            deferred.wait_upload_settled(&flow_cancel).await;
        }
        {
            let mut msg = rule_resp.to_http_message();
            msg.body_unavailable = Some(true);
            msg.body_unavailable_reason = Some(PAUSED_RESPONSE_REASON.to_string());
            inner.update_and_announce(flow_id, |rec| {
                rec.state = "complete".to_string();
                rec.status_code = Some(rule_resp.status_code);
                rec.response = Some(msg.clone());
                true
            });
        }
        return Ok(build_hyper_response(
            rule_resp.status_code,
            &rule_resp.headers,
            passthrough_incoming_body_held(upstream_body, Some(flow_handle)),
        ));
    }

    let is_sse = rule_resp
        .header("content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if is_sse
        && !matches!(rule_resp.status_code, 204 | 304)
        && !req.method.eq_ignore_ascii_case("HEAD")
    {
        // Run response-stage user rules (headers only) before SSE streaming. Without a matching
        // rule the stage is a no-op, so we avoid both the pre-rule record write and the blocking hop.
        if user_rules_match(
            &cfg.rules,
            paused_now,
            ctx,
            "response",
            &req.method,
            &req.url,
        ) {
            ensure_request_body_for_rules(req, &tee_deferred, &shared_req_body, &flow_cancel).await;
            inner.finish_deferred_save(flow_id);
            inner.update_record(flow_id, |rec| {
                rec.is_sse = Some(true);
                true
            });
            let orig_msg = rule_resp.to_http_message();
            let orig_val = serde_json::to_value(&orig_msg)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            let gates_clone = Arc::clone(&inner.gates);
            let pauses_clone = Arc::clone(pauses);
            let req_clone = req.clone();
            let resp_clone = rule_resp.clone();
            let mut ctx_clone = ctx.clone();
            let rules_snap = Arc::clone(&cfg.rules);

            let edited = tokio::task::spawn_blocking(move || {
                let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
                let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
                let res = process_user_rules(
                    &rules_snap,
                    &|| gates_clone.current_pause_and_epoch(),
                    &mut ctx_clone,
                    "response",
                    &req_clone,
                    Some(&resp_clone),
                    orig_val.clone(),
                    Some(script_exec),
                    Some(&gate_handler),
                );
                res.map(|v| (v, ctx_clone))
            })
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
            .map_err(|e| std::io::Error::other(e.to_string()))?;

            *ctx = edited.1;
            let (paused_sse, epoch_sse) = inner.pause_and_epoch();
            if paused_sse || epoch_sse != start_epoch {
                ctx.passthrough = true;
            }
            if ctx.bypass_rules(paused_sse) {
                ctx.response_processed = true;
                return Ok(build_hyper_response(
                    rule_resp.status_code,
                    &rule_resp.headers,
                    passthrough_incoming_body_held(upstream_body, Some(flow_handle)),
                ));
            }
            if edited.0 != serde_json::to_value(&orig_msg).unwrap_or_default() {
                streamglass_core::apply_message_to_response(&mut rule_resp, &edited.0, true)
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            }
        } else {
            let (paused_sse, epoch_sse) = inner.pause_and_epoch();
            if paused_sse || epoch_sse != start_epoch {
                ctx.passthrough = true;
            }
            if ctx.bypass_rules(paused_sse) {
                ctx.response_processed = true;
                return Ok(build_hyper_response(
                    rule_resp.status_code,
                    &rule_resp.headers,
                    passthrough_incoming_body_held(upstream_body, Some(flow_handle)),
                ));
            }
        }
        ctx.response_processed = true;

        let encoding = rule_resp.header("content-encoding");
        let decoder = match IncrementalSseDecoder::from_content_encoding(encoding) {
            Ok(d) => d,
            Err(err) => {
                inner.cancel_flow(flow_id, &err.to_string());
                return Err(std::io::Error::other(err.to_string()));
            }
        };

        rule_resp.headers.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("content-encoding") && !k.eq_ignore_ascii_case("content-length")
        });
        ctx.is_active_sse_stream = true;

        if let Some(ref deferred) = tee_deferred {
            deferred.wait_upload_settled(&flow_cancel).await;
        }
        {
            let msg = rule_resp.to_http_message();
            inner.update_and_announce(flow_id, |rec| {
                rec.state = "streaming".to_string();
                rec.is_sse = Some(true);
                rec.status_code = Some(rule_resp.status_code);
                rec.response = Some(msg.clone());
                rec.sse_diagnostics = Some(SseDiagnostics {
                    headers_at: Some(headers_at_s),
                    ..Default::default()
                });
                true
            });
        }

        let stream_body = spawn_sse_forwarding_stream(
            upstream_body,
            decoder,
            SseStreamContext {
                state: Arc::clone(&inner.state),
                gates: Arc::clone(&inner.gates),
                write_queue: inner.write_queue.clone(),
                events_tx: inner.events_tx.clone(),
                ctx: ctx.clone(),
                req: req.clone(),
                resp: rule_resp.clone(),
                headers_at_s,
                start_epoch,
                conn_cancel: flow_cancel,
                flow_hold: Some(flow_handle as Arc<dyn std::any::Any + Send + Sync>),
            },
            *timing_input,
        );
        return Ok(build_hyper_response(
            rule_resp.status_code,
            &rule_resp.headers,
            stream_body,
        ));
    }

    // Non-SSE response: decide buffering vs streaming preview (`large_body.py`)
    let decision = decide_response_buffering(
        &req.method,
        rule_resp.status_code,
        &rule_resp.headers,
        false,
    );

    match decision {
        LargeBodyDecision::StreamWithPreview => {
            stream_large_response(
                inner,
                flow_id,
                ctx,
                req,
                rule_resp,
                Vec::new(),
                upstream_body,
                tee_deferred,
                upload_spill_done,
                shared_req_body,
                timing_input,
                pauses,
                start_epoch,
                flow_cancel,
                flow_handle,
            )
            .await
        }
        LargeBodyDecision::DeferUnknownLength => {
            let (buffered, overflowed, mut body_rest) =
                collect_unknown_length_up_to_cap(upstream_body, MAX_BODY).await?;
            if overflowed {
                stream_large_response(
                    inner,
                    flow_id,
                    ctx,
                    req,
                    rule_resp,
                    buffered,
                    body_rest,
                    tee_deferred,
                    upload_spill_done,
                    shared_req_body,
                    timing_input,
                    pauses,
                    start_epoch,
                    flow_cancel,
                    flow_handle,
                )
                .await
            } else {
                let _ = &mut body_rest;
                finish_buffered_response(
                    inner,
                    flow_id,
                    ctx,
                    req,
                    parts,
                    rule_resp,
                    buffered,
                    tee_deferred,
                    upload_spill_done,
                    shared_req_body,
                    has_deferred_save,
                    req_body_len,
                    timing_input,
                    pauses,
                    start_epoch,
                    flow_cancel,
                    flow_handle,
                )
                .await
            }
        }
        LargeBodyDecision::Buffer => {
            let body_bytes = if req.method.eq_ignore_ascii_case("HEAD")
                || matches!(rule_resp.status_code, 101 | 204 | 304)
            {
                Vec::new()
            } else {
                let (b, overflowed) = collect_body_bounded(upstream_body, MAX_BODY).await?;
                if overflowed {
                    return Err(std::io::Error::other(
                        "Upstream body exceeded Content-Length",
                    ));
                }
                b
            };
            finish_buffered_response(
                inner,
                flow_id,
                ctx,
                req,
                parts,
                rule_resp,
                body_bytes,
                tee_deferred,
                upload_spill_done,
                shared_req_body,
                has_deferred_save,
                req_body_len,
                timing_input,
                pauses,
                start_epoch,
                flow_cancel,
                flow_handle,
            )
            .await
        }
    }
}

async fn wait_upload_spill_settled(
    mut rx: Option<watch::Receiver<bool>>,
    cancel: &CancellationToken,
) {
    let Some(ref mut rx) = rx else {
        return;
    };
    while !*rx.borrow() {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = cancel.cancelled() => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_large_response(
    inner: Arc<ProxyInner>,
    flow_id: &str,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    mut rule_resp: RuleResponse,
    initial_bytes: Vec<u8>,
    mut upstream_body: Incoming,
    tee_deferred: Option<Arc<DeferredSave>>,
    upload_spill_done: Option<watch::Receiver<bool>>,
    shared_req_body: Option<Bytes>,
    timing_input: &mut TimingInput,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Arc<ActiveFlowHandle>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let orig_headers = rule_resp.headers.clone();
    let orig_status = rule_resp.status_code;
    let cfg = inner.config();
    let (paused_before, _) = inner.pause_and_epoch();

    // Without a matching response rule the header stage is a no-op: skip the message build and
    // the blocking hop. A matching rule sees the headers as before streaming starts.
    if user_rules_match(
        &cfg.rules,
        paused_before,
        ctx,
        "response",
        &req.method,
        &req.url,
    ) {
        ensure_request_body_for_rules(req, &tee_deferred, &shared_req_body, &flow_cancel).await;
        inner.finish_deferred_save(flow_id);
        let pre_msg = pre_streaming_header_message(orig_headers.clone(), orig_status);
        let pre_val =
            serde_json::to_value(&pre_msg).map_err(|e| std::io::Error::other(e.to_string()))?;
        let rules_snap = Arc::clone(&cfg.rules);
        let gates_clone = Arc::clone(&inner.gates);
        let pauses_clone = Arc::clone(pauses);
        let req_clone = req.clone();
        let resp_clone = rule_resp.clone();
        let mut ctx_clone = ctx.clone();

        let edited = tokio::task::spawn_blocking(move || {
            let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
            let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
            let res = process_user_rules(
                &rules_snap,
                &|| gates_clone.current_pause_and_epoch(),
                &mut ctx_clone,
                "response",
                &req_clone,
                Some(&resp_clone),
                pre_val.clone(),
                Some(script_exec),
                Some(&gate_handler),
            );
            res.map(|v| (v, ctx_clone))
        })
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .map_err(|e| std::io::Error::other(e.to_string()))?;

        *ctx = edited.1;
        let (paused_after, epoch_after) = inner.pause_and_epoch();
        if paused_after || epoch_after != start_epoch {
            ctx.passthrough = true;
        }
        if !ctx.bypass_rules(paused_after)
            && edited.0 != serde_json::to_value(&pre_msg).unwrap_or_default()
        {
            let candidate_msg: HttpMessage = serde_json::from_value(edited.0.clone())
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            let has_body_edit =
                !candidate_msg.body.is_empty() || !candidate_msg.body_base64.is_empty();
            let edited_status = candidate_msg.status_code.unwrap_or(orig_status);
            validate_streamed_header_edit(
                &orig_headers,
                &candidate_msg.headers,
                edited_status,
                has_body_edit,
            )
            .map_err(|e| std::io::Error::other(e.to_string()))?;
            streamglass_core::apply_message_to_response(&mut rule_resp, &edited.0, true)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
        }
    } else {
        let (paused_after, epoch_after) = inner.pause_and_epoch();
        if paused_after || epoch_after != start_epoch {
            ctx.passthrough = true;
        }
    }
    ctx.response_processed = true;

    if matches!(rule_resp.status_code, 204 | 304) {
        rule_resp.headers.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("content-length")
                && !k.eq_ignore_ascii_case("transfer-encoding")
        });
        drop(upstream_body);
        if let Some(ref deferred) = tee_deferred {
            deferred.wait_upload_settled(&flow_cancel).await;
        }
        let ended_at = now_epoch_secs();
        timing_input.response_end_s = Some(ended_at);
        let p = *pauses.lock();
        timing_input.paused_request_ms = ctx.pauses.request_ms + p.request_ms;
        timing_input.paused_response_ms = ctx.pauses.response_ms + p.response_ms;
        let msg = rule_resp.to_http_message();
        let timings = compute_timings(timing_input);
        inner.update_and_announce(flow_id, |rec| {
            rec.state = "complete".to_string();
            rec.status_code = Some(rule_resp.status_code);
            rec.response = Some(msg.clone());
            rec.timings = Some(timings.clone());
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            true
        });
        return Ok(build_hyper_response(
            rule_resp.status_code,
            &rule_resp.headers,
            empty_box_body(),
        ));
    }

    let (out_tx, out_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
    let inner_stream = Arc::clone(&inner);
    let flow_id_owned = flow_id.to_string();
    let mut ctx_owned = ctx.clone();
    let req_owned = req.clone();
    let resp_owned = rule_resp.clone();
    let mut timing_owned = *timing_input;
    let pauses_owned = Arc::clone(pauses);

    tokio::spawn(async move {
        let _flow_hold = flow_handle;
        let (p_start, e_start) = inner_stream.pause_and_epoch();
        if p_start || e_start != start_epoch {
            ctx_owned.passthrough = true;
        }
        let mut spill = (!ctx_owned.bypass_rules(p_start)).then(|| {
            BodySpillWriter::start(
                inner_stream.bodies_dir.clone(),
                &flow_id_owned,
                BodySide::Response,
                &resp_owned.headers,
            )
        });
        let mut pause_rx = inner_stream.gates.subscribe_pause();

        let download_kbps = {
            let cfg = inner_stream.config();
            let (paused, _) = inner_stream.pause_and_epoch();
            if cfg.traffic_tools.network.enabled {
                network_for(
                    &cfg.traffic_tools.network,
                    paused,
                    &ctx_owned,
                    &req_owned.host(),
                )
                .map(|n| n.download_kbps)
                .unwrap_or(0)
            } else {
                0
            }
        };

        if !initial_bytes.is_empty() {
            let initial = Bytes::from(initial_bytes);
            let (p_now, e_now) = inner_stream.pause_and_epoch();
            if p_now || e_now != start_epoch {
                ctx_owned.passthrough = true;
            }
            let bypassed = ctx_owned.bypass_rules(p_now);
            if bypassed {
                if let Some(mut s) = spill.take() {
                    s.abort();
                }
            } else if let Some(s) = spill.as_mut() {
                s.push(initial.clone());
            }
            if !send_throttled_bytes(
                &out_tx,
                initial,
                download_kbps,
                bypassed.into(),
                &mut pause_rx,
                start_epoch,
                &flow_cancel,
            )
            .await
            {
                if let Some(mut s) = spill.take() {
                    s.abort();
                }
                return;
            }
        }

        loop {
            let next = tokio::select! {
                _ = flow_cancel.cancelled() => {
                    if let Some(mut s) = spill.take() {
                        s.abort();
                    }
                    inner_stream.cancel_flow(&flow_id_owned, "Flow cancelled");
                    return;
                }
                _ = out_tx.closed() => {
                    if let Some(mut s) = spill.take() {
                        s.abort();
                    }
                    inner_stream.cancel_flow(&flow_id_owned, "Client disconnected");
                    return;
                }
                frame = std::future::poll_fn(|cx| Pin::new(&mut upstream_body).poll_frame(cx)) => frame,
            };
            match next {
                None => break,
                Some(Err(err)) => {
                    if let Some(mut s) = spill.take() {
                        s.abort();
                    }
                    let msg = err.to_string();
                    let _ = out_tx.send(Err(std::io::Error::other(msg.clone()))).await;
                    inner_stream.cancel_flow(&flow_id_owned, &msg);
                    return;
                }
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        let (p_now, e_now) = inner_stream.pause_and_epoch();
                        if p_now || e_now != start_epoch {
                            ctx_owned.passthrough = true;
                        }
                        let bypassed = ctx_owned.bypass_rules(p_now);
                        if bypassed {
                            if let Some(mut s) = spill.take() {
                                s.abort();
                            }
                        } else if let Some(s) = spill.as_mut() {
                            s.push(data.clone());
                        }
                        if !send_throttled_bytes(
                            &out_tx,
                            data,
                            download_kbps,
                            bypassed.into(),
                            &mut pause_rx,
                            start_epoch,
                            &flow_cancel,
                        )
                        .await
                        {
                            if let Some(mut s) = spill.take() {
                                s.abort();
                            }
                            return;
                        }
                    }
                }
            }
        }

        if let Some(ref deferred) = tee_deferred {
            deferred.wait_upload_settled(&flow_cancel).await;
        }
        wait_upload_spill_settled(upload_spill_done, &flow_cancel).await;
        let ended_at = now_epoch_secs();
        timing_owned.response_end_s = Some(ended_at);
        let p = *pauses_owned.lock();
        timing_owned.paused_request_ms = ctx_owned.pauses.request_ms + p.request_ms;
        timing_owned.paused_response_ms = ctx_owned.pauses.response_ms + p.response_ms;

        let (finalized_msg, warning_text) = match spill {
            Some(s) => match s
                .finish(
                    resp_owned.headers.clone(),
                    None,
                    Some(resp_owned.status_code),
                )
                .await
            {
                Ok(msg) => (msg, None),
                Err(boxed) => {
                    let (warning, fallback_msg) = *boxed;
                    (fallback_msg, Some(warning))
                }
            },
            None => {
                let mut msg = resp_owned.to_http_message();
                msg.body_unavailable = Some(true);
                msg.body_unavailable_reason = Some(PAUSED_RESPONSE_REASON.to_string());
                (msg, None)
            }
        };
        let timings = compute_timings(&timing_owned);
        inner_stream.update_and_announce(&flow_id_owned, |rec| {
            rec.state = "complete".to_string();
            rec.status_code = Some(resp_owned.status_code);
            rec.response = Some(finalized_msg.clone());
            rec.timings = Some(timings.clone());
            if let Some(w) = &warning_text {
                rec.capture_warning = Some(w.clone());
            }
            if !ctx_owned.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx_owned.applied_rules.clone());
            }
            if !ctx_owned.logs.is_empty() {
                rec.logs = Some(ctx_owned.logs.clone());
            }
            true
        });
    });

    Ok(build_hyper_response(
        rule_resp.status_code,
        &rule_resp.headers,
        receiver_to_box_body(out_rx),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn finish_buffered_response(
    inner: Arc<ProxyInner>,
    flow_id: &str,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    parts: &UrlParts,
    mut rule_resp: RuleResponse,
    body_bytes: Vec<u8>,
    tee_deferred: Option<Arc<DeferredSave>>,
    upload_spill_done: Option<watch::Receiver<bool>>,
    shared_req_body: Option<Bytes>,
    has_deferred_save: bool,
    req_body_len: usize,
    timing_input: &mut TimingInput,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Arc<ActiveFlowHandle>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    rule_resp.body = Some(body_bytes);
    timing_input.response_end_s = Some(now_epoch_secs());

    let cfg = inner.config();
    let (paused_stage, _) = inner.pause_and_epoch();
    let mut resp_opt = Some(rule_resp);

    // Scripts, breakpoint gates and Rewrite body edits can block or take time, so they run on the
    // blocking pool. A response no rule can touch runs the (then trivial) stage in place on the
    // flow's own request, context and response instead of cloning them across threads.
    let needs_blocking = !cfg.traffic_tools.rewrite_rules.is_empty()
        || user_rules_match(
            &cfg.rules,
            paused_stage,
            ctx,
            "response",
            &req.method,
            &req.url,
        );
    if needs_blocking {
        ensure_request_body_for_rules(req, &tee_deferred, &shared_req_body, &flow_cancel).await;
        inner.finish_deferred_save(flow_id);
        let gates_clone = Arc::clone(&inner.gates);
        let pauses_clone = Arc::clone(pauses);
        let mut ctx_clone = ctx.clone();
        let mut req_clone = req.clone();
        let cfg_clone = Arc::clone(&cfg);
        let mut resp_in = resp_opt.take();

        let res = tokio::task::spawn_blocking(move || {
            let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
            let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
            let out = execute_response_stage(
                &cfg_clone.rules,
                &cfg_clone.traffic_tools.rewrite_rules,
                &|| gates_clone.current_pause_and_epoch(),
                &mut ctx_clone,
                &mut req_clone,
                &mut resp_in,
                Some(script_exec),
                Some(&gate_handler),
            );
            out.map(|()| (ctx_clone, req_clone, resp_in))
        })
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .map_err(|e| std::io::Error::other(e.to_string()))?;

        *ctx = res.0;
        *req = res.1;
        resp_opt = res.2;
    } else {
        execute_response_stage(
            &cfg.rules,
            &cfg.traffic_tools.rewrite_rules,
            &|| inner.pause_and_epoch(),
            ctx,
            req,
            &mut resp_opt,
            None,
            None,
        )
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    }
    let mut final_resp = resp_opt.unwrap_or_default();

    let p = *pauses.lock();
    timing_input.paused_request_ms = ctx.pauses.request_ms + p.request_ms;
    timing_input.paused_response_ms = ctx.pauses.response_ms + p.response_ms;
    let timings = if ctx.map_local_id.is_some() {
        None
    } else {
        Some(compute_timings(timing_input))
    };

    let (paused_now, epoch_now) = inner.pause_and_epoch();
    if paused_now || epoch_now != start_epoch {
        ctx.passthrough = true;
    }
    let bypassed = ctx.bypass_rules(paused_now);

    wait_upload_spill_settled(upload_spill_done, &flow_cancel).await;
    let wire_bytes = Bytes::from(final_resp.body.take().unwrap_or_default());
    let defer_completion = has_deferred_save
        || req_body_len >= DEFER_PENDING_SAVE_MIN_BODY
        || wire_bytes.len() >= DEFER_PENDING_SAVE_MIN_BODY;

    if defer_completion {
        let completion = PendingCompletion {
            status_code: final_resp.status_code,
            headers: final_resp.headers.clone(),
            body: wire_bytes.clone(),
            is_streamed: final_resp.is_streamed,
            bypassed,
            timings,
            applied_rules: ctx.applied_rules.clone(),
            logs: ctx.logs.clone(),
        };
        inner.defer_completion(flow_id, completion);
    } else {
        // Small flows complete synchronously so callers observe the stored record immediately.
        let build_message = || {
            build_or_spill_message(
                &inner.bodies_dir,
                flow_id,
                BodySide::Response,
                final_resp.headers.clone(),
                wire_bytes.as_ref(),
                final_resp.is_streamed,
                bypassed,
                None,
                Some(final_resp.status_code),
            )
        };
        let mut prebuilt = Some(build_message());
        inner.update_and_announce(flow_id, |rec| {
            let (msg, warn) = prebuilt.take().unwrap_or_else(build_message);
            rec.state = "complete".to_string();
            rec.status_code = Some(final_resp.status_code);
            rec.response = Some(msg);
            if let Some(w) = warn {
                rec.capture_warning = Some(w);
            }
            rec.timings = timings.clone();
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            true
        });
    }

    Ok(build_throttled_response(
        &inner,
        ctx,
        &parts.host,
        final_resp.status_code,
        &final_resp.headers,
        wire_bytes,
        start_epoch,
        flow_cancel,
        Some(flow_handle),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn forward_websocket_upgrade(
    inner: Arc<ProxyInner>,
    conn_id: &str,
    flow_id: String,
    client_ip: String,
    client_port: u16,
    rule_req: &mut RuleRequest,
    client_upgrade: Option<hyper::upgrade::OnUpgrade>,
    passthrough: bool,
    conn_cancel: CancellationToken,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let parts = parse_url_parts(&rule_req.url).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid WebSocket URL")
    })?;
    let is_https = parts.scheme.eq_ignore_ascii_case("https");

    // Strip `Sec-WebSocket-Extensions` (`04-rust-crate-blueprint.md §2`)
    if !passthrough {
        rule_req
            .headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case("sec-websocket-extensions"));
    }

    let (tcp_stream, _) = match connect_upstream_tcp(
        &inner,
        conn_id,
        &client_ip,
        client_port,
        &parts.host,
        parts.port,
    )
    .await
    {
        Ok(pair) => pair,
        Err(msg) => {
            if !passthrough {
                inner.cancel_flow(&flow_id, &msg);
            }
            return Ok(plain_response(StatusCode::BAD_GATEWAY, &msg));
        }
    };
    let _ = tcp_stream.set_nodelay(true);

    let mut req_builder = Request::builder()
        .method(rule_req.method.as_str())
        .uri(parts.path.as_str());
    let mut has_host = false;
    for (k, v) in &rule_req.headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            req_builder = req_builder.header(name, val);
        }
    }
    if !has_host {
        req_builder = req_builder.header(http::header::HOST, default_host_header(&parts));
    }
    let up_req = req_builder
        .body(empty_box_body())
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let mut up_resp =
        match send_websocket_upgrade(&inner, &parts, is_https, tcp_stream, up_req).await {
            Ok(resp) => resp,
            Err(msg) => {
                if !passthrough {
                    inner.cancel_flow(&flow_id, &msg);
                }
                return Ok(plain_response(StatusCode::BAD_GATEWAY, &msg));
            }
        };

    let status = up_resp.status();
    let resp_headers = extract_headers(up_resp.headers());

    if !passthrough {
        inner.update_and_announce(&flow_id, |rec| {
            rec.state = "complete".to_string();
            rec.status_code = Some(status.as_u16());
            rec.response = Some(HttpMessage {
                headers: resp_headers.clone(),
                status_code: Some(status.as_u16()),
                ..Default::default()
            });
            true
        });
    }

    if status == StatusCode::SWITCHING_PROTOCOLS
        && let Some(c_upg) = client_upgrade
    {
        let u_upg = hyper::upgrade::on(&mut up_resp);
        let conn_guard = inner.conn_tracker.guard(conn_id);
        tokio::spawn(async move {
            let _conn_guard = conn_guard;
            let Ok(client_upgraded) = c_upg.await else {
                return;
            };
            let Ok(upstream_upgraded) = u_upg.await else {
                return;
            };
            let mut c_io = TokioIo::new(client_upgraded);
            let mut u_io = TokioIo::new(upstream_upgraded);
            tokio::select! {
                _ = conn_cancel.cancelled() => {}
                _ = tokio::io::copy_bidirectional(&mut c_io, &mut u_io) => {}
            }
        });
        return Ok(build_hyper_response(
            status.as_u16(),
            &resp_headers,
            empty_box_body(),
        ));
    }

    Ok(build_hyper_response(
        status.as_u16(),
        &resp_headers,
        passthrough_incoming_body(up_resp.into_body()),
    ))
}

/// Send the upgrade request over a dedicated HTTP/1.1 connection and return the server's answer.
async fn send_websocket_upgrade(
    inner: &ProxyInner,
    parts: &UrlParts,
    is_https: bool,
    tcp_stream: TcpStream,
    request: Request<ProxyBoxBody>,
) -> Result<Response<Incoming>, String> {
    if !is_https {
        return send_http1_upgrade(tcp_stream, request).await;
    }
    let client_cfg = inner
        .tls
        .upstream_client_config(vec![b"http/1.1".to_vec()])
        .map_err(|e| e.to_string())?;
    let server_name = upstream_server_name(&parts.host).map_err(|e| e.to_string())?;
    let tls_stream = tokio::time::timeout(
        UPSTREAM_TLS_TIMEOUT,
        TlsConnector::from(client_cfg).connect(server_name, tcp_stream),
    )
    .await
    .map_err(|_| format!("Upstream TLS handshake timed out ({})", parts.host))?
    .map_err(|e| format!("Upstream TLS handshake failed ({}): {e}", parts.host))?;
    send_http1_upgrade(tls_stream, request).await
}

async fn send_http1_upgrade<S>(
    stream: S,
    request: Request<ProxyBoxBody>,
) -> Result<Response<Incoming>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    sender
        .send_request(request)
        .await
        .map_err(|e| format!("WebSocket upgrade failed: {e}"))
}

#[allow(clippy::too_many_arguments)]
async fn forward_passthrough_upstream_stream(
    inner: Arc<ProxyInner>,
    conn_id: &str,
    client_ip: &str,
    client_port: u16,
    req: &RuleRequest,
    parts: &UrlParts,
    body: ProxyBoxBody,
    _conn_cancel: CancellationToken,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let resp = match send_upstream(
        &inner,
        conn_id,
        client_ip,
        client_port,
        req,
        parts,
        body,
        None,
        None,
    )
    .await
    {
        Ok(resp) => resp,
        Err(UpstreamFailure::Build(err)) => return Err(err),
        Err(
            UpstreamFailure::Connect(msg)
            | UpstreamFailure::Tls(msg)
            | UpstreamFailure::Request(msg),
        ) => return Ok(plain_response(StatusCode::BAD_GATEWAY, &msg)),
    };

    let status = resp.status().as_u16();
    let headers = extract_headers(resp.headers());
    Ok(build_hyper_response(
        status,
        &headers,
        passthrough_incoming_body(resp.into_body()),
    ))
}

async fn check_lan_flow_async(
    inner: &ProxyInner,
    client_ip: &str,
    host: &str,
    port: u16,
    allow_setup_site: bool,
) -> Result<(), String> {
    if parse_address(client_ip).is_some_and(|ip| ip.is_loopback()) {
        return Ok(());
    }
    let resolved = resolve_host_ips(host, port).await;
    let setup_port = allow_setup_site
        .then(|| inner.active_setup_port())
        .flatten();
    let (res, prune, revision) = {
        let mut st = inner.state.lock();
        let mgmt_port = st.management_port;
        let mut settings_copy = st.settings.clone();
        let (res, prune) = st.lan_guard.check_flow_with_prune_and_setup_port(
            &mut settings_copy,
            mgmt_port,
            setup_port,
            client_ip,
            host,
            &resolved,
            port,
            now_epoch_secs(),
        );
        st.settings = settings_copy;
        if prune.changed {
            if !prune.expired_ips.is_empty() {
                if let Err(err) = st.persist_config() {
                    tracing::warn!(error = %err, "Failed to persist expired LAN approvals");
                }
            }
            st.changed(None);
        }
        (res, prune, st.revision)
    };
    inner.conn_tracker.close_ids(&prune.closed_connection_ids);
    if prune.changed {
        let _ = inner.events_tx.send(ProxyEvent::StateChanged { revision });
    }
    res
}

async fn connect_upstream_tcp(
    inner: &Arc<ProxyInner>,
    conn_id: &str,
    client_ip: &str,
    client_port: u16,
    host: &str,
    port: u16,
) -> Result<(TcpStream, IpAddr), String> {
    let addr_str =
        resolve_upstream_dial(inner, conn_id, client_ip, client_port, host, port, false).await?;
    connect_upstream_dial(inner, client_ip, host, port, &addr_str, false).await
}

/// Apply Android alias routing and the pre-connect LAN-guard check, and return the `host:port`
/// to dial. Runs for every request, including those that reuse a pooled connection.
async fn resolve_upstream_dial(
    inner: &Arc<ProxyInner>,
    conn_id: &str,
    client_ip: &str,
    client_port: u16,
    host: &str,
    port: u16,
    allow_setup_site: bool,
) -> Result<String, String> {
    let mut dial_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let is_loopback = parse_address(client_ip).is_some_and(|ip| ip.is_loopback());
    if is_loopback && dial_host == "10.0.2.2" {
        let proxy_port = {
            let listen_port = inner
                .listen_addr_cache
                .lock()
                .map(|a| a.port())
                .unwrap_or(0);
            let cfg_port = inner.state.lock().settings.proxy_port;
            if cfg_port > 0 { cfg_port } else { listen_port }
        };
        if inner
            .attribution
            .check_android_alias_route(inner, conn_id, client_ip, client_port, proxy_port)
            .await
        {
            dial_host = "127.0.0.1".to_string();
        }
    }

    if is_lan_client_addr(client_ip) {
        check_lan_flow_async(inner, client_ip, host, port, allow_setup_site).await?;
    }

    Ok(if dial_host.contains(':') {
        format!("[{dial_host}]:{port}")
    } else {
        format!("{dial_host}:{port}")
    })
}

/// Dial `addr_str` and run the post-connect LAN-guard peer check.
async fn connect_upstream_dial(
    inner: &Arc<ProxyInner>,
    client_ip: &str,
    host: &str,
    port: u16,
    addr_str: &str,
    allow_setup_site: bool,
) -> Result<(TcpStream, IpAddr), String> {
    let stream = tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(addr_str))
        .await
        .map_err(|_| format!("Upstream connect timed out ({addr_str})"))?
        .map_err(|e| format!("Upstream connect failed ({addr_str}): {e}"))?;
    let _ = stream.set_nodelay(true);
    configure_tcp_keepalive(&stream);
    let peer = stream
        .peer_addr()
        .map_err(|e| format!("Failed to read peer address: {e}"))?;
    let listen = *inner.listen_addr_cache.lock();
    if is_own_listener(listen, stream.local_addr().ok(), peer) {
        // Forwarding would reconnect to this listener and repeat until descriptors run out.
        return Err(format!(
            "Proxy loop: {host}:{port} is this Streamglass proxy, so the request was not forwarded."
        ));
    }
    let peer_ip = peer.ip();
    check_upstream_peer(inner, client_ip, host, port, peer_ip, allow_setup_site)?;
    Ok((stream, peer_ip))
}

/// True when an upstream connection reached this proxy's own listener.
///
/// A connection to one of this Mac's addresses uses that address as its local end, so a peer
/// on the listening port that is loopback, equals the local end, or equals the bound address
/// is the proxy itself.
fn is_own_listener(
    listen: Option<SocketAddr>,
    local: Option<SocketAddr>,
    peer: SocketAddr,
) -> bool {
    let Some(listen) = listen else {
        return false;
    };
    let canonical = |ip: IpAddr| ip.to_canonical();
    let peer_ip = canonical(peer.ip());
    peer.port() == listen.port()
        && (peer_ip.is_loopback()
            || local.is_some_and(|l| canonical(l.ip()) == peer_ip)
            || (!listen.ip().is_unspecified() && canonical(listen.ip()) == peer_ip))
}

/// LAN clients may only reach peers the LAN guard allows; checked on fresh and reused connections.
fn check_upstream_peer(
    inner: &ProxyInner,
    client_ip: &str,
    host: &str,
    port: u16,
    peer_ip: IpAddr,
    allow_setup_site: bool,
) -> Result<(), String> {
    if is_lan_client_addr(client_ip) {
        let setup_port = allow_setup_site
            .then(|| inner.active_setup_port())
            .flatten();
        let st = inner.state.lock();
        if let Some(reason) = st.lan_guard.check_connected_peer_with_setup_port(
            &st.settings,
            st.management_port,
            setup_port,
            client_ip,
            host,
            peer_ip,
            port,
        ) {
            return Err(reason);
        }
    }
    Ok(())
}

const UPSTREAM_ALPN: &str = "h2,http/1.1";

/// Why an upstream request could not be sent.
enum UpstreamFailure {
    /// The request head could not be built.
    Build(std::io::Error),
    /// Dialing, LAN-guard, or alias routing failed.
    Connect(String),
    /// The upstream TLS handshake failed.
    Tls(String),
    /// HTTP handshake or request exchange failed.
    Request(String),
}

fn is_idempotent_method(method: &str) -> bool {
    ["GET", "HEAD", "OPTIONS", "TRACE", "PUT", "DELETE"]
        .iter()
        .any(|m| method.eq_ignore_ascii_case(m))
}

fn upstream_head(
    req: &RuleRequest,
    parts: &UrlParts,
    is_h2: bool,
) -> Result<Request<()>, UpstreamFailure> {
    build_upstream_http_request(req, parts, is_h2)
        .map_err(|e| UpstreamFailure::Build(std::io::Error::other(e.to_string())))
}

/// Send `req` upstream, reusing a keep-alive connection owned by the same client connection when
/// one is ready, otherwise dialing a new TCP (and TLS) connection and keeping it for later
/// requests on that client connection.
///
/// Reused connections leave the connect/TLS timing fields empty, matching how the timings view
/// treats a request that needed no handshake.
#[allow(clippy::too_many_arguments)]
async fn send_upstream(
    inner: &Arc<ProxyInner>,
    conn_id: &str,
    client_ip: &str,
    client_port: u16,
    req: &RuleRequest,
    parts: &UrlParts,
    mut body: ProxyBoxBody,
    retry_body: Option<&(dyn Fn() -> ProxyBoxBody + Sync)>,
    mut timing: Option<&mut TimingInput>,
) -> Result<Response<Incoming>, UpstreamFailure> {
    let is_https = parts.scheme.eq_ignore_ascii_case("https");
    let allow_setup_site = !is_https;
    let dial = resolve_upstream_dial(
        inner,
        conn_id,
        client_ip,
        client_port,
        &parts.host,
        parts.port,
        allow_setup_site,
    )
    .await
    .map_err(UpstreamFailure::Connect)?;
    let key = UpstreamKey {
        tls: is_https,
        dial: dial.clone(),
        host: parts.host.to_ascii_lowercase(),
        alpn: UPSTREAM_ALPN,
        network: inner.upstream_pools.network(),
    };
    let pool = inner.upstream_pools.get(conn_id);

    if let Some((mut sender, peer_ip)) = pool.as_ref().and_then(|p| p.checkout(&key)) {
        check_upstream_peer(
            inner,
            client_ip,
            &parts.host,
            parts.port,
            peer_ip,
            allow_setup_site,
        )
        .map_err(UpstreamFailure::Connect)?;
        if let Some(t) = timing.as_deref_mut() {
            t.connect_start_s = None;
            t.tcp_setup_s = None;
            t.tls_setup_s = None;
        }
        let request = upstream_head(req, parts, sender.is_h2())?.map(|()| body);
        let sent = match &mut sender {
            UpstreamSender::H1(s) => s.try_send_request(request).await,
            UpstreamSender::H2(s) => s.try_send_request(request).await,
        };
        match sent {
            Ok(resp) => {
                if let Some(pool) = &pool {
                    pool.checkin(key, sender, peer_ip);
                }
                return Ok(resp);
            }
            Err(mut err) => {
                if sender.is_h2()
                    && let Some(pool) = &pool
                {
                    pool.evict_unready_h2(&key);
                }
                body = match (err.take_message(), retry_body) {
                    // Not written to the connection: safe to send on a new one.
                    (Some(unsent), _) => unsent.into_body(),
                    // Written, but the body is buffered and the method idempotent.
                    (None, Some(rebuild)) => rebuild(),
                    (None, None) => {
                        return Err(UpstreamFailure::Request(err.into_error().to_string()));
                    }
                };
                tracing::debug!(conn_id, dial = %dial, "Reused upstream connection failed; retrying on a new connection");
            }
        }
    }

    if let Some(t) = timing.as_deref_mut() {
        t.connect_start_s = Some(now_epoch_secs());
    }
    let (tcp_stream, peer_ip) = connect_upstream_dial(
        inner,
        client_ip,
        &parts.host,
        parts.port,
        &dial,
        allow_setup_site,
    )
    .await
    .map_err(UpstreamFailure::Connect)?;
    let _ = tcp_stream.set_nodelay(true);
    if let Some(t) = timing.as_deref_mut() {
        t.tcp_setup_s = Some(now_epoch_secs());
    }

    let mut sender = if is_https {
        let client_cfg = inner
            .tls
            .upstream_client_config(vec![b"h2".to_vec(), b"http/1.1".to_vec()])
            .map_err(|e| UpstreamFailure::Build(std::io::Error::other(e.to_string())))?;
        let server_name = upstream_server_name(&parts.host)
            .map_err(|e| UpstreamFailure::Build(std::io::Error::other(e.to_string())))?;
        let tls_stream = tokio::time::timeout(
            UPSTREAM_TLS_TIMEOUT,
            TlsConnector::from(client_cfg).connect(server_name, tcp_stream),
        )
        .await
        .map_err(|_| UpstreamFailure::Tls("Upstream TLS handshake timed out".to_string()))?
        .map_err(|e| UpstreamFailure::Tls(e.to_string()))?;
        if let Some(t) = timing.as_deref_mut() {
            t.tls_setup_s = Some(now_epoch_secs());
        }
        if tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice()) {
            let (sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
                .timer(TokioTimer::new())
                .keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
                .keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT)
                .keep_alive_while_idle(true)
                .handshake(TokioIo::new(tls_stream))
                .await
                .map_err(|e| UpstreamFailure::Request(e.to_string()))?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            UpstreamSender::H2(sender)
        } else {
            UpstreamSender::H1(spawn_http1_upstream(TokioIo::new(tls_stream)).await?)
        }
    } else {
        UpstreamSender::H1(spawn_http1_upstream(TokioIo::new(tcp_stream)).await?)
    };

    let request = upstream_head(req, parts, sender.is_h2())?.map(|()| body);
    let resp = match &mut sender {
        UpstreamSender::H1(s) => s.send_request(request).await,
        UpstreamSender::H2(s) => s.send_request(request).await,
    }
    .map_err(|e| UpstreamFailure::Request(e.to_string()))?;
    if let Some(pool) = &pool {
        pool.checkin(key, sender, peer_ip);
    }
    Ok(resp)
}

async fn spawn_http1_upstream<T>(
    io: TokioIo<T>,
) -> Result<hyper::client::conn::http1::SendRequest<ProxyBoxBody>, UpstreamFailure>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (sender, conn) = hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .handshake(io)
        .await
        .map_err(|e| UpstreamFailure::Request(e.to_string()))?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(sender)
}

async fn resolve_host_ips(host: &str, port: u16) -> Vec<IpAddr> {
    if let Some(ip) = parse_address(host) {
        return vec![ip];
    }
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    match tokio::net::lookup_host((clean, port)).await {
        Ok(addrs) => addrs.map(|sa| sa.ip()).collect(),
        Err(_) => Vec::new(),
    }
}

fn build_upstream_http_request(
    req: &RuleRequest,
    parts: &UrlParts,
    is_h2: bool,
) -> Result<Request<()>, CoreError> {
    let uri_str = if is_h2 {
        format_url_parts(parts)
    } else {
        parts.path.clone()
    };
    let uri: Uri = uri_str
        .parse()
        .map_err(|e| CoreError::Validation(format!("Invalid upstream URI: {e}")))?;
    let method = Method::from_bytes(req.method.as_bytes())
        .map_err(|e| CoreError::Validation(format!("Invalid HTTP method: {e}")))?;

    let mut builder = Request::builder().method(method).uri(uri);
    let mut has_host = false;
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("connection")
            || k.eq_ignore_ascii_case("proxy-connection")
            || k.eq_ignore_ascii_case("keep-alive")
            || k.eq_ignore_ascii_case("te")
            || k.eq_ignore_ascii_case("trailer")
            || k.eq_ignore_ascii_case("transfer-encoding")
            || k.eq_ignore_ascii_case("upgrade")
        {
            continue;
        }
        if k.eq_ignore_ascii_case("host") {
            if is_h2 {
                continue;
            }
            has_host = true;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            builder = builder.header(name, val);
        }
    }
    if !is_h2 && !has_host {
        builder = builder.header(http::header::HOST, default_host_header(parts));
    }
    if is_h2 {
        builder = builder.version(Version::HTTP_2);
    }
    builder
        .body(())
        .map_err(|e| CoreError::Validation(format!("Failed to build request: {e}")))
}

fn default_host_header(parts: &UrlParts) -> String {
    if parts.port == streamglass_core::default_port_for_scheme(&parts.scheme) {
        if parts.host.contains(':') {
            format!("[{}]", parts.host)
        } else {
            parts.host.clone()
        }
    } else if parts.host.contains(':') {
        format!("[{}]:{}", parts.host, parts.port)
    } else {
        format!("{}:{}", parts.host, parts.port)
    }
}

fn build_upload_body(
    bytes: Bytes,
    upload_kbps: u64,
    bypassed: bool,
    inner: &ProxyInner,
    start_epoch: u64,
    cancel: CancellationToken,
) -> ProxyBoxBody {
    if bytes.is_empty() {
        return empty_box_body();
    }
    if bypassed || upload_kbps == 0 {
        return full_box_body(bytes);
    }
    let mut pause_rx = inner.gates.subscribe_pause();
    let (tx, rx) = mpsc::channel(16);
    tokio::spawn(async move {
        let _ = send_throttled_bytes(
            &tx,
            bytes,
            upload_kbps,
            false.into(),
            &mut pause_rx,
            start_epoch,
            &cancel,
        )
        .await;
    });
    receiver_to_box_body(rx)
}

struct UploadSpillTask {
    inner: Arc<ProxyInner>,
    flow_id: String,
    url: String,
    method: String,
    headers: Vec<(String, String)>,
    writer: BodySpillWriter,
    done_tx: watch::Sender<bool>,
}

#[allow(clippy::too_many_arguments)]
fn build_streamed_upload_body(
    prefix: Vec<u8>,
    mut rest: Incoming,
    upload_kbps: u64,
    bypassed: bool,
    mut pause_rx: watch::Receiver<(bool, u64)>,
    start_epoch: u64,
    cancel: CancellationToken,
    mut spill: Option<UploadSpillTask>,
) -> ProxyBoxBody {
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
    tokio::spawn(async move {
        let mut completed = true;
        if !prefix.is_empty() {
            let prefix_bytes = Bytes::from(prefix);
            if let Some(s) = spill.as_mut() {
                s.writer.push(prefix_bytes.clone());
            }
            if !send_throttled_bytes(
                &tx,
                prefix_bytes,
                upload_kbps,
                bypassed.into(),
                &mut pause_rx,
                start_epoch,
                &cancel,
            )
            .await
            {
                completed = false;
            }
        }
        if completed {
            while let Some(frame_res) =
                std::future::poll_fn(|cx| Pin::new(&mut rest).poll_frame(cx)).await
            {
                match frame_res {
                    Ok(frame) => match frame.into_data() {
                        Ok(data) => {
                            if !data.is_empty() {
                                if let Some(s) = spill.as_mut() {
                                    s.writer.push(data.clone());
                                }
                                if !send_throttled_bytes(
                                    &tx,
                                    data,
                                    upload_kbps,
                                    bypassed.into(),
                                    &mut pause_rx,
                                    start_epoch,
                                    &cancel,
                                )
                                .await
                                {
                                    completed = false;
                                    break;
                                }
                            }
                        }
                        Err(other_frame) => {
                            if tx.send(Ok(other_frame)).await.is_err() {
                                completed = false;
                                break;
                            }
                        }
                    },
                    Err(err) => {
                        completed = false;
                        let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                        break;
                    }
                }
            }
        }

        if let Some(mut task) = spill.take() {
            if completed {
                let (req_msg, req_warn) = match task
                    .writer
                    .finish(task.headers, Some((task.url, task.method)), None)
                    .await
                {
                    Ok(msg) => (msg, None),
                    Err(boxed) => {
                        let (warn, fallback_msg) = *boxed;
                        (fallback_msg, Some(warn))
                    }
                };
                task.inner.update_and_announce(&task.flow_id, |rec| {
                    rec.request = Some(req_msg.clone());
                    if let Some(w) = &req_warn {
                        rec.capture_warning = Some(w.clone());
                    }
                    true
                });
            } else {
                task.writer.abort();
            }
            let _ = task.done_tx.send(true);
        }
    });
    receiver_to_box_body(rx)
}

#[allow(clippy::too_many_arguments)]
fn build_throttled_response(
    inner: &ProxyInner,
    ctx: &FlowRuleContext,
    host: &str,
    status_code: u16,
    headers: &[(String, String)],
    body_bytes: Bytes,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Option<Arc<ActiveFlowHandle>>,
) -> Response<ProxyBoxBody> {
    let (paused, _) = inner.pause_and_epoch();
    let bypassed = ctx.bypass_rules(paused);
    let download_kbps = {
        let cfg = inner.config();
        if cfg.traffic_tools.network.enabled {
            network_for(&cfg.traffic_tools.network, paused, ctx, host)
                .map(|n| n.download_kbps)
                .unwrap_or(0)
        } else {
            0
        }
    };

    let body = if body_bytes.is_empty() || bypassed || download_kbps == 0 {
        full_box_body(body_bytes)
    } else {
        let (tx, rx) = mpsc::channel(16);
        let mut pause_rx = inner.gates.subscribe_pause();
        tokio::spawn(async move {
            let _flow_hold = flow_handle;
            let _ = send_throttled_bytes(
                &tx,
                body_bytes,
                download_kbps,
                false.into(),
                &mut pause_rx,
                start_epoch,
                &flow_cancel,
            )
            .await;
        });
        receiver_to_box_body(rx)
    };
    build_hyper_response(status_code, headers, body)
}

fn passthrough_incoming_body(body: Incoming) -> ProxyBoxBody {
    passthrough_incoming_body_held(body, None)
}

fn passthrough_incoming_body_held(
    mut body: Incoming,
    flow_handle: Option<Arc<ActiveFlowHandle>>,
) -> ProxyBoxBody {
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
    tokio::spawn(async move {
        let _flow_hold = flow_handle;
        while let Some(frame_res) =
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            match frame_res {
                Ok(frame) => {
                    if tx.send(Ok(frame)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    break;
                }
            }
        }
    });
    receiver_to_box_body(rx)
}

fn build_hyper_response(
    status_code: u16,
    headers: &[(String, String)],
    body: ProxyBoxBody,
) -> Response<ProxyBoxBody> {
    let status = StatusCode::from_u16(status_code).unwrap_or(StatusCode::OK);
    let mut builder = Response::builder().status(status);
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("transfer-encoding")
            || (k.eq_ignore_ascii_case("connection") && status != StatusCode::SWITCHING_PROTOCOLS)
            || k.eq_ignore_ascii_case("keep-alive")
        {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            builder = builder.header(name, val);
        }
    }
    builder.body(body).unwrap_or_else(|_| {
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(empty_box_body())
            .unwrap()
    })
}

fn plain_response(status: StatusCode, text: &str) -> Response<ProxyBoxBody> {
    let mut response = Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(full_box_body(Bytes::from(text.as_bytes().to_vec())))
        .unwrap();
    response.extensions_mut().insert(ProxyGeneratedReply);
    response
}

fn extract_headers(map: &HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(map.len());
    for (k, v) in map {
        if let Ok(val) = v.to_str() {
            out.push((k.as_str().to_string(), val.to_string()));
        }
    }
    out
}

fn parse_connect_authority(uri: &Uri) -> Option<(String, u16)> {
    let auth = uri.authority()?.as_str();
    if let Some(rest) = auth.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(443);
        return Some((host, port));
    }
    if let Some((h, p_str)) = auth.rsplit_once(':')
        && let Ok(p) = p_str.parse::<u16>()
    {
        return Some((h.to_string(), p));
    }
    Some((auth.to_string(), 443))
}

fn format_authority(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn build_normalized_url(
    req: &Request<Incoming>,
    is_https: bool,
    connect_target: Option<&(String, u16)>,
) -> Option<(String, UrlParts)> {
    let uri = req.uri();
    let scheme = uri
        .scheme_str()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| {
            if is_https {
                "https".to_string()
            } else {
                "http".to_string()
            }
        });
    let default_port = streamglass_core::default_port_for_scheme(&scheme);

    let authority_str = uri
        .authority()
        .map(|a| a.as_str().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            req.headers()
                .get(http::header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
                .filter(|s| !s.is_empty())
        });

    let (host, port) = if let Some(auth) = authority_str {
        let host_port = auth.rsplit('@').next().unwrap_or(&auth);
        if let Some(rest) = host_port.strip_prefix('[') {
            let end = rest.find(']')?;
            let h = rest[..end].to_string();
            let p = rest[end + 1..]
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(default_port);
            (h, p)
        } else if let Some((h, p_str)) = host_port.rsplit_once(':')
            && let Ok(p) = p_str.parse::<u16>()
        {
            (h.to_string(), p)
        } else {
            (host_port.to_string(), default_port)
        }
    } else if let Some((h, p)) = connect_target {
        (h.clone(), *p)
    } else {
        return None;
    };

    let raw_path = uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/");
    let path = if raw_path.starts_with('/') {
        raw_path.to_string()
    } else {
        "/".to_string()
    };
    let parts = UrlParts {
        scheme,
        host,
        port,
        path,
    };
    let url = format_url_parts(&parts);
    Some((url, parts))
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    req.headers()
        .get(http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

fn is_websocket_upgrade_headers(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket"))
}

/// Initial buffer size for collecting `body`: its announced length, bounded by `cap` and by
/// [`BODY_PREALLOC_MAX`] so a peer that announces a huge length and never sends it cannot make
/// the proxy reserve more than that.
fn body_prealloc(body: &Incoming, cap: usize) -> Vec<u8> {
    let hint = usize::try_from(Body::size_hint(body).lower()).unwrap_or(usize::MAX);
    Vec::with_capacity(hint.min(cap).min(BODY_PREALLOC_MAX))
}

/// Upper bound of [`body_prealloc`].
const BODY_PREALLOC_MAX: usize = 4 * 1024 * 1024;

async fn collect_body_bounded(
    mut body: Incoming,
    cap: usize,
) -> Result<(Vec<u8>, bool), std::io::Error> {
    let mut out = body_prealloc(&body, cap);
    while let Some(frame_res) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
    {
        let frame = frame_res.map_err(|e| std::io::Error::other(e.to_string()))?;
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > cap {
                return Ok((out, true));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok((out, false))
}

async fn collect_unknown_length_up_to_cap(
    mut body: Incoming,
    cap: usize,
) -> Result<(Vec<u8>, bool, Incoming), std::io::Error> {
    let mut out = body_prealloc(&body, cap);
    while let Some(frame_res) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
    {
        let frame = frame_res.map_err(|e| std::io::Error::other(e.to_string()))?;
        if let Ok(data) = frame.into_data() {
            if out.len().saturating_add(data.len()) > cap {
                out.extend_from_slice(&data);
                return Ok((out, true, body));
            }
            out.extend_from_slice(&data);
        }
    }
    Ok((out, false, body))
}

/// Briefly drain and discard an oversized rejected request body (bounded by bytes and wall time)
/// so HTTP/1.1 clients finish writing before we reply with `413` instead of hitting a kernel
/// `TCP RST` (`ECONNRESET` / `"error writing a body to connection"`).
async fn drain_rejected_body(mut body: Incoming) {
    const MAX_DRAIN_BYTES: usize = 16 * 1024 * 1024;
    const DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async move {
        let mut drained = 0usize;
        while drained < MAX_DRAIN_BYTES {
            match std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        drained = drained.saturating_add(data.len());
                    }
                }
                _ => break,
            }
        }
    })
    .await;
}
