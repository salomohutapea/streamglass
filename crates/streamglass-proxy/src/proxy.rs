//! Full HTTP/1.1 + HTTP/2 forward & MITM proxy server (`ProxyRuntime`),
//! LAN guard & live connection tracking, WebSocket upgrade tunneling,
//! large-body streaming previews, Network Conditioner delays/throttling,
//! and wake/settings lifecycle hooks.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri, Version,
};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto as server_auto;
use parking_lot::{Mutex, RwLock};
use rustls_pki_types::CertificateDer;
use streamglass_core::lan_guard::{is_lan_client_addr, parse_address};
use streamglass_core::storage::now_epoch_secs;
use streamglass_core::{
    AppAttributionResolver, AppAttributionResult, CaptureAnnotation, CaptureRecord, CoreError,
    DecodedGateEdit, EngineState, FlowRuleContext, GateResolution, HmacApprovalStamp, HttpMessage,
    LargeBodyDecision, MAX_BODY, MAX_PREVIEW, MAX_RECORDS, PauseAccumulator, RequestStageInput,
    RequestStageOutcome, RuleRequest, RuleResponse, SSL_INTERRUPTION_REASON, ScriptExecutor,
    SettingsUpdate, SettingsUpdateOutcome, SseDiagnostics, StreamPreviewAccumulator, TimingInput,
    UrlParts, ValidatedReplayRequest, WAKE_RESET_REASON, compute_timings,
    decide_response_buffering, execute_request_stage, execute_response_headers_stage,
    execute_response_stage, format_url_parts, network_for, parse_url_parts,
    pre_streaming_header_message, process_user_rules, restore_flow_on_pause,
    validate_streamed_header_edit,
};
use streamglass_scripts::ScriptSandbox;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore, broadcast, mpsc, oneshot, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::ca::CertAuthority;
use crate::events::{ProxyEvent, WakeResult};
use crate::gates::{GateManager, SandboxScriptBridge};
use crate::replay::{
    ReplayDispatcher, ReplayJob, ReplayManager, ReplayRequestInput, StartRepeatJobRequest,
};
use crate::sse_stream::{
    IncrementalSseDecoder, ProxyBoxBody, RecordWriteQueue, SseStreamContext, cancellable_delay,
    empty_box_body, full_box_body, receiver_to_box_body, send_throttled_bytes,
    spawn_map_local_sse_stream, spawn_sse_forwarding_stream,
};
use crate::tls::{
    TlsConfigBuilder, TlsFailureTracker, compile_tls_allowlist, is_host_allowlisted,
    upstream_server_name,
};
use crate::upstream_pool::{UpstreamKey, UpstreamPools, UpstreamSender};
use crate::{ProxyError, SharedProxyState, ring_crypto_provider};

const ANDROID_ALIAS_ANNOTATION: &str =
    "Routed to this Mac (127.0.0.1), preserving the original URL.";
const LARGE_MAP_LOCAL_REASON: &str =
    "Map Local response exceeds body retention limit; bounded preview retained.";
const PAUSED_RESPONSE_REASON: &str =
    "Capture was paused; the complete response body was not retained.";

/// Configuration options for [`ProxyRuntime`].
#[derive(Clone)]
pub struct ProxyConfig {
    pub confdir: PathBuf,
    pub extra_upstream_roots: Vec<CertificateDer<'static>>,
    pub app_resolver: Option<Arc<dyn AppAttributionResolver>>,
    pub script_sandbox: Option<Arc<ScriptSandbox>>,
    pub mcp_approval_key: Option<Vec<u8>>,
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
        }
    }
}

struct TrackedConnection {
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
                cancel: cancel.clone(),
                active_flows: Arc::clone(&active_flows),
            },
        );
        (cancel, active_flows)
    }

    fn unregister(&self, conn_id: &str) {
        self.connections.lock().remove(conn_id);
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

/// Safe lock-based per-connection OS attribution entry.
struct ConnAttribution {
    result: RwLock<AppAttributionResult>,
    android_alias_routed: AtomicBool,
    records: Mutex<Vec<String>>,
    disconnected: AtomicBool,
    done: Notify,
    finished: AtomicBool,
}

struct AttributionManager {
    resolver: Option<Arc<dyn AppAttributionResolver>>,
    semaphore: Arc<Semaphore>,
    backlog: Arc<Semaphore>,
    entries: Mutex<HashMap<String, Arc<ConnAttribution>>>,
    shutdown_cancel: Mutex<CancellationToken>,
}

impl AttributionManager {
    fn new(resolver: Option<Arc<dyn AppAttributionResolver>>) -> Self {
        Self {
            resolver,
            semaphore: Arc::new(Semaphore::new(16)),
            backlog: Arc::new(Semaphore::new(16 + 64)),
            entries: Mutex::new(HashMap::new()),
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
        self.entries.lock().clear();
    }

    fn start_lookup(
        &self,
        inner: &Arc<ProxyInner>,
        conn_id: &str,
        client_ip: &str,
        client_port: u16,
        proxy_port: u16,
    ) -> Option<Arc<ConnAttribution>> {
        if let Some(existing) = self.entries.lock().get(conn_id) {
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
            android_alias_routed: AtomicBool::new(false),
            records: Mutex::new(Vec::new()),
            disconnected: AtomicBool::new(false),
            done: Notify::new(),
            finished: AtomicBool::new(false),
        });
        {
            let mut map = self.entries.lock();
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

                let record_ids: Vec<String> = entry_bg.records.lock().clone();
                if !record_ids.is_empty() {
                    let alias_routed = entry_bg.android_alias_routed.load(Ordering::Acquire);
                    let mut updated = Vec::new();
                    {
                        let mut st = inner_bg.state.lock();
                        for rid in record_ids {
                            if let Some(mut rec) = st.records.get(&rid).cloned() {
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
                                let rec_id = rec.id.clone();
                                let rec_state = rec.state.clone();
                                if st.save_record(rec).is_ok() {
                                    updated.push((rec_id, rec_state));
                                }
                            }
                        }
                        let rev = st.revision;
                        drop(st);
                        if !updated.is_empty() {
                            for (id, state) in updated {
                                let _ = inner_bg
                                    .events_tx
                                    .send(ProxyEvent::RecordUpdated { id, state });
                            }
                            let _ = inner_bg
                                .events_tx
                                .send(ProxyEvent::StateChanged { revision: rev });
                        }
                    }
                }
            }
            entry_bg.finished.store(true, Ordering::Release);
            entry_bg.done.notify_waiters();
            if entry_bg.disconnected.load(Ordering::Acquire) {
                let mut map = inner_bg.attribution.entries.lock();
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
        self.entries.lock().get(conn_id).map(Arc::clone)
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
        let mut map = self.entries.lock();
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
            let record_ids: Vec<String> = entry.records.lock().clone();
            if !record_ids.is_empty() {
                let mut updated = Vec::new();
                let mut st = inner.state.lock();
                for rid in record_ids {
                    if let Some(mut rec) = st.records.get(&rid).cloned()
                        && rec.host.as_deref() == Some("10.0.2.2")
                        && rec.annotation.is_none()
                    {
                        rec.annotation = Some(CaptureAnnotation {
                            note: ANDROID_ALIAS_ANNOTATION.to_string(),
                            color: String::new(),
                        });
                        let rec_id = rec.id.clone();
                        let rec_state = rec.state.clone();
                        if st.save_record(rec).is_ok() {
                            updated.push((rec_id, rec_state));
                        }
                    }
                }
                let rev = st.revision;
                drop(st);
                if !updated.is_empty() {
                    for (id, state) in updated {
                        let _ = inner
                            .events_tx
                            .send(ProxyEvent::RecordUpdated { id, state });
                    }
                    let _ = inner
                        .events_tx
                        .send(ProxyEvent::StateChanged { revision: rev });
                }
            }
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
    ca: Arc<CertAuthority>,
    tls: TlsConfigBuilder,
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

        let inner = Arc::new(ProxyInner {
            state,
            ca,
            tls,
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
        });

        Ok(Self { inner })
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

        self.inner.write_queue.flush().await;
        *self.inner.listen_addr_cache.lock() = None;
        self.inner.running.store(false, Ordering::Release);
        {
            let mut st = self.inner.state.lock();
            st.proxy_running = false;
            st.changed(None);
        }
        let _ = self.inner.events_tx.send(ProxyEvent::ProxyStatusChanged {
            running: false,
            error: String::new(),
        });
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
            let is_https = rule_req.scheme().eq_ignore_ascii_case("https");
            let resp = execute_http_flow(
                inner,
                "replay",
                flow_id,
                "127.0.0.1".to_string(),
                0,
                is_https,
                &mut rule_req,
                None,
                None,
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
    fn cancel_flow(&self, flow_id: &str, reason: &str) {
        if let Some(tok) = self.flow_cancels.lock().get(flow_id) {
            tok.cancel();
        }
        self.gates.cancel_record(flow_id, reason);
        let saved = {
            let mut guard = self.state.lock();
            if let Some(mut rec) = guard.records.get(flow_id).cloned()
                && rec.state != "interrupted"
            {
                rec.state = "error".to_string();
                if rec.error.is_none() {
                    rec.error = Some(reason.to_string());
                }
                let rec_state = rec.state.clone();
                if guard.save_record(rec).is_ok() {
                    Some((rec_state, guard.revision))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((rec_state, rev)) = saved {
            let _ = self.events_tx.send(ProxyEvent::RecordUpdated {
                id: flow_id.to_string(),
                state: rec_state,
            });
            let _ = self
                .events_tx
                .send(ProxyEvent::StateChanged { revision: rev });
        }
    }

    fn register_flow_cancel(&self, flow_id: &str, token: CancellationToken) {
        self.flow_cancels.lock().insert(flow_id.to_string(), token);
    }

    fn unregister_flow_cancel(&self, flow_id: &str) {
        self.flow_cancels.lock().remove(flow_id);
    }

    fn attribute_record(&self, conn_id: &str, record: &mut CaptureRecord) {
        record.application = None;
        record.client_is_local = None;
        record.device_id = None;
        record.device_name = None;
        record.device_kind = None;

        if let Some(entry) = self.attribution.get(conn_id) {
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
            let mut recs = entry.records.lock();
            if recs.len() >= MAX_RECORDS {
                recs.remove(0);
            }
            if !recs.contains(&record.id) {
                recs.push(record.id.clone());
            }
        } else if let Some(resolver) = &self.attribution.resolver
            && !resolver.can_attribute_client(&record.device)
        {
            // LAN clients still need the explicit remote marker for device setup.
            record.client_is_local = Some(false);
        }
    }

    fn save_record_now(&self, record: CaptureRecord) {
        self.save_record_with_connection(record, None);
    }

    fn save_record_for_connection(&self, conn_id: &str, record: CaptureRecord) {
        self.save_record_with_connection(record, Some(conn_id));
    }

    fn save_record_with_connection(&self, mut record: CaptureRecord, conn_id: Option<&str>) {
        let id = record.id.clone();
        let state = record.state.clone();
        let mut guard = self.state.lock();
        if let Some(conn_id) = conn_id {
            // Register and persist the initial capture under the same state lock.
            // An attribution result cannot backfill the capture before it exists.
            self.attribute_record(conn_id, &mut record);
        }
        if guard.save_record(record).is_ok() {
            let rev = guard.revision;
            drop(guard);
            let _ = self.events_tx.send(ProxyEvent::RecordUpdated { id, state });
            let _ = self
                .events_tx
                .send(ProxyEvent::StateChanged { revision: rev });
        }
    }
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

        let conn_id = Uuid::new_v4().to_string();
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

    if let Err(reason) = check_lan_flow_async(&inner, &client_ip, &host, port).await {
        return Ok(plain_response(StatusCode::FORBIDDEN, &reason));
    }

    let (paused, tls_domains) = {
        let st = inner.state.lock();
        (st.settings.capture_paused, st.settings.tls_domains.clone())
    };
    let patterns = compile_tls_allowlist(&tls_domains);
    let inspect_tls = is_host_allowlisted(&patterns, &host, port);

    let authority = format_authority(&host, port);
    let tunnel_id = if paused {
        None
    } else {
        let id = Uuid::new_v4().to_string();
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
            let upgraded = match upgrade_fut.await {
                Ok(u) => u,
                Err(err) => {
                    tracing::debug!(error = %err, "CONNECT upgrade failed");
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
            let tls_stream = match acceptor.accept(TokioIo::new(upgraded)).await {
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
                    let paused_now = inner_mitm.state.lock().settings.capture_paused;
                    if let Some(tid) = tunnel_id_mitm {
                        let rec_opt = {
                            let st = inner_mitm.state.lock();
                            st.records.get(&tid).cloned()
                        };
                        if let Some(mut rec) = rec_opt {
                            rec.tls_failure = Some(failure);
                            rec.ssl_inspected = Some(true);
                            rec.state = "error".to_string();
                            rec.error = Some(reason);
                            inner_mitm.save_record_now(rec);
                        }
                    } else if !paused_now {
                        let tid = Uuid::new_v4().to_string();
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
                let rec_opt = {
                    let st = inner_mitm.state.lock();
                    st.records.get(&tid).cloned()
                };
                if let Some(mut rec) = rec_opt
                    && !matches!(rec.state.as_str(), "error" | "interrupted")
                {
                    rec.state = "complete".to_string();
                    rec.ssl_inspected = Some(true);
                    if rec.tls_failure.is_none() {
                        rec.tls_failure = Some(TlsFailureTracker::closed_after_handshake_info(
                            now_epoch_secs(),
                        ));
                    }
                    inner_mitm.save_record_now(rec);
                }
            }
        });

        return Ok(Response::builder()
            .status(StatusCode::OK)
            .body(empty_box_body())
            .unwrap());
    }

    // Opaque CONNECT tunnel (not allowlisted for SSL inspection)
    let (mut upstream_tcp, resolved_ip) =
        match connect_upstream_tcp(&inner, &conn_id, &client_ip, client_port, &host, port).await {
            Ok(pair) => pair,
            Err(err) => {
                if let Some(tid) = tunnel_id {
                    inner.cancel_flow(&tid, &err);
                }
                return Ok(plain_response(StatusCode::BAD_GATEWAY, &err));
            }
        };

    if let Some(tid) = &tunnel_id {
        let rec_opt = {
            let st = inner.state.lock();
            st.records.get(tid).cloned()
        };
        if let Some(mut rec) = rec_opt
            && rec.state != "interrupted"
        {
            rec.state = "connected".to_string();
            inner.save_record_now(rec);
        }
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
        let upgraded = match upgrade_fut.await {
            Ok(u) => u,
            Err(err) => {
                tracing::debug!(error = %err, "Opaque CONNECT upgrade failed");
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
            let rec_opt = {
                let st = inner_tunnel.state.lock();
                st.records.get(&tid).cloned()
            };
            if let Some(mut rec) = rec_opt
                && !matches!(rec.state.as_str(), "error" | "interrupted")
            {
                rec.state = "complete".to_string();
                inner_tunnel.save_record_now(rec);
            }
        }
    });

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

    let url = match build_normalized_url(&req, is_https, connect_target.as_ref()) {
        Some(u) => u,
        None => {
            return Ok(plain_response(
                StatusCode::BAD_REQUEST,
                "Missing Host or absolute URL",
            ));
        }
    };
    let parts = parse_url_parts(&url).unwrap_or(UrlParts {
        scheme: if is_https { "https" } else { "http" }.to_string(),
        host: String::new(),
        port: if is_https { 443 } else { 80 },
        path: "/".to_string(),
    });

    if let Err(reason) = check_lan_flow_async(&inner, &client_ip, &parts.host, parts.port).await {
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

    let paused = inner.state.lock().settings.capture_paused;
    let flow_id = Uuid::new_v4().to_string();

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
            passthrough_incoming_body(body),
            conn_cancel,
        )
        .await;
    }

    // Check upload cap when Map Local or Block is active (`service.py:981-992`)
    {
        let st = inner.state.lock();
        let ctx_tmp = FlowRuleContext::new(&flow_id, &client_ip);
        if let Some((status, msg)) = streamglass_core::check_request_upload_limit(
            &st.traffic_tools.map_local_rules,
            &st.traffic_tools.block_rules,
            st.settings.capture_paused,
            &ctx_tmp,
            &method,
            &url,
            &headers,
        ) {
            drop(st);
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
            return Ok(plain_response(
                StatusCode::from_u16(status).unwrap_or(StatusCode::PAYLOAD_TOO_LARGE),
                &msg,
            ));
        }
    }

    let known_upload_len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());

    let (req_body_bytes, overflowed, overflow_rest) = if known_upload_len
        .is_some_and(|l| l > MAX_BODY)
    {
        (Vec::new(), true, Some(body))
    } else {
        let (collected, ov, rest) = collect_unknown_length_up_to_cap(body, MAX_BODY).await?;
        if ov {
            let st = inner.state.lock();
            let ctx_tmp = FlowRuleContext::new(&flow_id, &client_ip);
            let map_local_active = st.traffic_tools.map_local_rules.iter().any(|r| r.enabled);
            let block_needed = streamglass_core::needs_request_buffer(
                &st.traffic_tools.block_rules,
                st.settings.capture_paused,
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
                drop(st);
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
                return Ok(plain_response(StatusCode::PAYLOAD_TOO_LARGE, &msg));
            }
            (collected, true, Some(rest))
        } else {
            (collected, false, None)
        }
    };

    let mut rule_req = RuleRequest {
        url,
        method,
        headers,
        body: if overflowed {
            Vec::new()
        } else {
            req_body_bytes.clone()
        },
        is_streamed: overflowed,
        body_unavailable: overflowed,
    };
    let streamed_upload = overflow_rest.map(|rest| (req_body_bytes, rest));

    execute_http_flow(
        inner,
        conn_id,
        flow_id,
        client_ip,
        client_port,
        is_https,
        &mut rule_req,
        client_upgrade,
        streamed_upload,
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
    rule_req: &mut RuleRequest,
    client_upgrade: Option<hyper::upgrade::OnUpgrade>,
    streamed_upload: Option<(Vec<u8>, Incoming)>,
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

    let (_, start_epoch) = inner.gates.current_pause_and_epoch();
    let mut ctx = FlowRuleContext::new(&flow_id, &client_ip);

    // Network Conditioner initial delayMs (`service.py:993-996`)
    {
        let (delay_ms, paused_now, epoch_now) = {
            let st = inner.state.lock();
            let d = network_for(
                &st.traffic_tools.network,
                st.settings.capture_paused,
                &ctx,
                &rule_req.host(),
            )
            .map(|n| n.delay_ms)
            .unwrap_or(0);
            (d, st.settings.capture_paused, st.capture_epoch)
        };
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
        }
    }

    if flow_cancel.is_cancelled() {
        cancel_on_drop.disarm();
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            "Flow cancelled",
        ));
    }

    let original_req_msg = rule_req.to_http_message();
    let parts = parse_url_parts(&rule_req.url).unwrap_or(UrlParts {
        scheme: if is_https { "https" } else { "http" }.to_string(),
        host: String::new(),
        port: if is_https { 443 } else { 80 },
        path: "/".to_string(),
    });

    if !ctx.bypass_rules(inner.state.lock().settings.capture_paused) {
        let rec = CaptureRecord {
            id: flow_id.clone(),
            kind: "request".to_string(),
            is_encrypted: Some(false),
            ssl_inspected: Some(is_https),
            host: Some(parts.host),
            port: Some(parts.port),
            url: rule_req.url.clone(),
            method: rule_req.method.clone(),
            device: client_ip.clone(),
            started_at,
            state: "pending".to_string(),
            event_count: 0,
            events: Vec::new(),
            request: Some(original_req_msg),
            ..Default::default()
        };
        inner.save_record_for_connection(conn_id, rec);
    }

    let pauses = Arc::new(Mutex::new(PauseAccumulator::default()));
    let (may_change, rules_snap, tools_snap, scenarios_snap, used_snap) = {
        let st = inner.state.lock();
        let has_tools = st.traffic_tools.map_local_rules.iter().any(|r| r.enabled)
            || st.scenarios.iter().any(|s| s.enabled)
            || !st.traffic_tools.map_remote_rules.is_empty()
            || !st.traffic_tools.rewrite_rules.is_empty()
            || !st.traffic_tools.block_rules.is_empty();
        let mc = has_tools || !st.rules.is_empty();
        (
            mc,
            st.rules.clone(),
            st.traffic_tools.clone(),
            st.scenarios.clone(),
            st.scenario_used.clone(),
        )
    };

    let gates_clone = Arc::clone(&inner.gates);
    let pauses_clone = Arc::clone(&pauses);
    let mut req_clone = rule_req.clone();
    let mut ctx_clone = ctx.clone();
    let mut used_clone = used_snap;

    let stage_res = tokio::task::spawn_blocking(move || {
        let mut resp_opt: Option<RuleResponse> = None;
        let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
        let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
        let cfg = RequestStageInput {
            rules: &rules_snap,
            block_rules: &tools_snap.block_rules,
            map_local_rules: &tools_snap.map_local_rules,
            map_remote_rules: &tools_snap.map_remote_rules,
            rewrite_rules: &tools_snap.rewrite_rules,
            scenarios: &scenarios_snap,
        };
        let outcome = execute_request_stage(
            &cfg,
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

    let (outcome, next_ctx, next_req, mut synthetic_resp, next_used) = match stage_res {
        Ok(Ok(tuple)) => tuple,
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
    };

    ctx = next_ctx;
    *rule_req = next_req;
    {
        let (paused_now, epoch_now) = inner.gates.current_pause_and_epoch();
        if paused_now || epoch_now != start_epoch {
            ctx.passthrough = true;
            if ctx.map_local_id.is_some() {
                restore_flow_on_pause(&mut ctx, rule_req, &mut synthetic_resp);
            }
        }
        let mut st = inner.state.lock();
        st.scenario_used.extend(next_used);
    }

    if let RequestStageOutcome::CloseConnection(ref reason) = outcome
        && !ctx.passthrough
    {
        {
            let rec_opt = {
                let st = inner.state.lock();
                st.records.get(&flow_id).cloned()
            };
            if let Some(mut rec) = rec_opt {
                if !ctx.applied_rules.is_empty() {
                    rec.applied_rules = Some(ctx.applied_rules.clone());
                }
                if !ctx.logs.is_empty() {
                    rec.logs = Some(ctx.logs.clone());
                }
                inner.save_record_now(rec);
            }
        }
        cancel_on_drop.disarm();
        inner.cancel_flow(&flow_id, reason);
        return Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            reason.clone(),
        ));
    }

    let forwarded_at_s = now_epoch_secs();
    timing_input.forwarded_at_s = Some(forwarded_at_s);

    if may_change && !ctx.bypass_rules(inner.state.lock().settings.capture_paused) {
        let rec_opt = {
            let st = inner.state.lock();
            st.records.get(&flow_id).cloned()
        };
        if let Some(mut rec) = rec_opt {
            rec.request = Some(rule_req.to_http_message());
            rec.url = rule_req.url.clone();
            rec.method = rule_req.method.clone();
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            inner.save_record_now(rec);
        }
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
        let bypassed_ws = ctx.bypass_rules(inner.state.lock().settings.capture_paused);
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

    let res = forward_to_upstream(
        Arc::clone(&inner),
        conn_id,
        &flow_id,
        &client_ip,
        client_port,
        &mut ctx,
        rule_req,
        streamed_upload,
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

    let (paused, rules_snap, rewrite_snap) = {
        let st = inner.state.lock();
        (
            st.settings.capture_paused,
            st.rules.clone(),
            st.traffic_tools.rewrite_rules.clone(),
        )
    };

    let mut resp_opt = Some(resp);
    execute_response_headers_stage(&rewrite_snap, paused, ctx, req, &mut resp_opt);
    let Some(mut resp) = resp_opt else {
        return Ok(None);
    };

    let is_sse = resp
        .header("content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if is_sse {
        {
            let mut st = inner.state.lock();
            if let Some(mut rec) = st.records.get(flow_id).cloned() {
                rec.is_sse = Some(true);
                let _ = st.save_record(rec);
            }
        }
        let gates_clone = Arc::clone(&inner.gates);
        let pauses_clone = Arc::clone(pauses);
        let req_clone = req.clone();
        let mut ctx_clone = ctx.clone();
        let original_msg = resp.to_http_message();
        let original_val = serde_json::to_value(&original_msg)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let resp_clone = resp.clone();
        let rules_clone = rules_snap.clone();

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
            let rec_opt = {
                let st = inner.state.lock();
                st.records.get(flow_id).cloned()
            };
            if let Some(mut rec) = rec_opt {
                rec.state = "streaming".to_string();
                rec.is_sse = Some(true);
                rec.status_code = Some(resp.status_code);
                rec.response = Some(resp.to_http_message());
                rec.sse_diagnostics = Some(SseDiagnostics {
                    headers_at: Some(headers_at_s),
                    ..Default::default()
                });
                inner.save_record_now(rec);
            }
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
        let captured = HttpMessage {
            headers: resp.headers.clone(),
            status_code: Some(resp.status_code),
            body_unavailable: Some(true),
            body_bytes: Some(raw_bytes.len() as u64),
            body_preview: Some(String::from_utf8_lossy(preview_slice).into_owned()),
            body_preview_bytes: Some(preview_slice.len() as u64),
            body_unavailable_reason: Some(LARGE_MAP_LOCAL_REASON.to_string()),
            ..Default::default()
        };
        {
            let rec_opt = {
                let st = inner.state.lock();
                st.records.get(flow_id).cloned()
            };
            if let Some(mut rec) = rec_opt {
                rec.state = "complete".to_string();
                rec.status_code = Some(resp.status_code);
                rec.response = Some(captured);
                if !ctx.logs.is_empty() {
                    rec.logs = Some(ctx.logs.clone());
                }
                inner.save_record_now(rec);
            }
        }
        return Ok(Some(build_throttled_response(
            inner,
            ctx,
            req,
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

    let res = tokio::task::spawn_blocking(move || {
        let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
        let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
        let out = execute_response_stage(
            &rules_snap,
            &rewrite_snap,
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
        let rec_opt = {
            let st = inner.state.lock();
            st.records.get(flow_id).cloned()
        };
        if let Some(mut rec) = rec_opt {
            rec.state = "complete".to_string();
            rec.status_code = Some(resp.status_code);
            rec.response = Some(resp.to_http_message());
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            inner.save_record_now(rec);
        }
    }

    let body_bytes = Bytes::from(resp.body.unwrap_or_default());
    Ok(Some(build_throttled_response(
        inner,
        ctx,
        req,
        resp.status_code,
        &resp.headers,
        body_bytes,
        start_epoch,
        flow_cancel,
        Some(flow_handle),
    )))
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
    streamed_upload: Option<(Vec<u8>, Incoming)>,
    timing_input: &mut TimingInput,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Arc<ActiveFlowHandle>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let parts = parse_url_parts(&req.url).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid request URL")
    })?;
    let upload_kbps = {
        let st = inner.state.lock();
        network_for(
            &st.traffic_tools.network,
            st.settings.capture_paused,
            ctx,
            &parts.host,
        )
        .map(|n| n.upload_kbps)
        .unwrap_or(0)
    };
    let (paused_up, epoch_up) = inner.gates.current_pause_and_epoch();
    if paused_up || epoch_up != start_epoch {
        ctx.passthrough = true;
    }
    let bypassed_upload = ctx.bypass_rules(paused_up);
    let buffered_upload = streamed_upload.is_none();
    let req_body = match streamed_upload {
        Some((prefix, rest)) => build_streamed_upload_body(
            prefix,
            rest,
            upload_kbps,
            bypassed_upload,
            inner.gates.subscribe_pause(),
            start_epoch,
            flow_cancel.clone(),
        ),
        None => build_upload_body(
            Bytes::from(req.body.clone()),
            upload_kbps,
            bypassed_upload,
            inner.gates.subscribe_pause(),
            start_epoch,
            flow_cancel.clone(),
        ),
    };
    // A buffered body can be rebuilt, so an idempotent request that lands on a keep-alive
    // connection the server has just closed is retried once on a fresh connection.
    let rebuild_body = || {
        build_upload_body(
            Bytes::from(req.body.clone()),
            upload_kbps,
            bypassed_upload,
            inner.gates.subscribe_pause(),
            start_epoch,
            flow_cancel.clone(),
        )
    };
    let retry_body: Option<&(dyn Fn() -> ProxyBoxBody + Sync)> = (buffered_upload
        && is_idempotent_method(&req.method))
    .then_some(&rebuild_body as &(dyn Fn() -> ProxyBoxBody + Sync));

    let upstream_resp = match send_upstream(
        &inner,
        conn_id,
        client_ip,
        client_port,
        req,
        &parts,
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
            {
                let mut st = inner.state.lock();
                if let Some(mut rec) = st.records.get(flow_id).cloned() {
                    rec.tls_failure = Some(failure);
                    let _ = st.save_record(rec);
                }
            }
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

    let (paused_hdr, rewrite_snap, rules_snap) = {
        let st = inner.state.lock();
        (
            st.settings.capture_paused,
            st.traffic_tools.rewrite_rules.clone(),
            st.rules.clone(),
        )
    };

    let mut resp_opt = Some(rule_resp);
    execute_response_headers_stage(&rewrite_snap, paused_hdr, ctx, req, &mut resp_opt);
    rule_resp = resp_opt.unwrap();

    let (paused_now, epoch_now) = inner.gates.current_pause_and_epoch();
    if paused_now || epoch_now != start_epoch {
        ctx.passthrough = true;
    }
    if ctx.bypass_rules(paused_now) {
        ctx.response_processed = true;
        {
            let rec_opt = {
                let st = inner.state.lock();
                st.records.get(flow_id).cloned()
            };
            if let Some(mut rec) = rec_opt {
                let mut msg = rule_resp.to_http_message();
                msg.body_unavailable = Some(true);
                msg.body_unavailable_reason = Some(PAUSED_RESPONSE_REASON.to_string());
                rec.state = "complete".to_string();
                rec.status_code = Some(rule_resp.status_code);
                rec.response = Some(msg);
                inner.save_record_now(rec);
            }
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
        {
            let mut st = inner.state.lock();
            if let Some(mut rec) = st.records.get(flow_id).cloned() {
                rec.is_sse = Some(true);
                let _ = st.save_record(rec);
            }
        }

        // Run response-stage user rules (headers only) before SSE streaming
        let orig_msg = rule_resp.to_http_message();
        let orig_val =
            serde_json::to_value(&orig_msg).map_err(|e| std::io::Error::other(e.to_string()))?;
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
        let (paused_sse, epoch_sse) = inner.gates.current_pause_and_epoch();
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

        {
            let rec_opt = {
                let st = inner.state.lock();
                st.records.get(flow_id).cloned()
            };
            if let Some(mut rec) = rec_opt {
                rec.state = "streaming".to_string();
                rec.is_sse = Some(true);
                rec.status_code = Some(rule_resp.status_code);
                rec.response = Some(rule_resp.to_http_message());
                rec.sse_diagnostics = Some(SseDiagnostics {
                    headers_at: Some(headers_at_s),
                    ..Default::default()
                });
                inner.save_record_now(rec);
            }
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
                    rule_resp,
                    buffered,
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
                rule_resp,
                body_bytes,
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

#[allow(clippy::too_many_arguments)]
async fn stream_large_response(
    inner: Arc<ProxyInner>,
    flow_id: &str,
    ctx: &mut FlowRuleContext,
    req: &mut RuleRequest,
    mut rule_resp: RuleResponse,
    initial_bytes: Vec<u8>,
    mut upstream_body: Incoming,
    timing_input: &mut TimingInput,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Arc<ActiveFlowHandle>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let orig_headers = rule_resp.headers.clone();
    let orig_status = rule_resp.status_code;
    let pre_msg = pre_streaming_header_message(orig_headers.clone(), orig_status);
    let pre_val =
        serde_json::to_value(&pre_msg).map_err(|e| std::io::Error::other(e.to_string()))?;

    let rules_snap = inner.state.lock().rules.clone();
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
    let (paused_after, epoch_after) = inner.gates.current_pause_and_epoch();
    if paused_after || epoch_after != start_epoch {
        ctx.passthrough = true;
    }
    if !ctx.bypass_rules(paused_after)
        && edited.0 != serde_json::to_value(&pre_msg).unwrap_or_default()
    {
        let candidate_msg: HttpMessage = serde_json::from_value(edited.0.clone())
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let has_body_edit = !candidate_msg.body.is_empty() || !candidate_msg.body_base64.is_empty();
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
    ctx.response_processed = true;

    if matches!(rule_resp.status_code, 204 | 304) {
        rule_resp.headers.retain(|(k, _)| {
            !k.eq_ignore_ascii_case("content-length")
                && !k.eq_ignore_ascii_case("transfer-encoding")
        });
        drop(upstream_body);
        let ended_at = now_epoch_secs();
        timing_input.response_end_s = Some(ended_at);
        let p = *pauses.lock();
        timing_input.paused_request_ms = ctx.pauses.request_ms + p.request_ms;
        timing_input.paused_response_ms = ctx.pauses.response_ms + p.response_ms;
        let rec_opt = {
            let st = inner.state.lock();
            st.records.get(flow_id).cloned()
        };
        if let Some(mut rec) = rec_opt {
            rec.state = "complete".to_string();
            rec.status_code = Some(rule_resp.status_code);
            rec.response = Some(rule_resp.to_http_message());
            rec.timings = Some(compute_timings(timing_input));
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            inner.save_record_now(rec);
        }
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
        let mut acc = StreamPreviewAccumulator::new();
        let mut warning_text: Option<String> = None;
        let mut pause_rx = inner_stream.gates.subscribe_pause();

        let download_kbps = {
            let st = inner_stream.state.lock();
            network_for(
                &st.traffic_tools.network,
                st.settings.capture_paused,
                &ctx_owned,
                &req_owned.host(),
            )
            .map(|n| n.download_kbps)
            .unwrap_or(0)
        };

        if !initial_bytes.is_empty() {
            if let Some(w) = acc.observe_chunk(&initial_bytes) {
                warning_text = Some(w.to_string());
            }
            let (p_now, e_now) = inner_stream.gates.current_pause_and_epoch();
            if p_now || e_now != start_epoch {
                ctx_owned.passthrough = true;
            }
            let bypassed = ctx_owned.bypass_rules(p_now);
            if !send_throttled_bytes(
                &out_tx,
                Bytes::from(initial_bytes),
                download_kbps,
                bypassed.into(),
                &mut pause_rx,
                start_epoch,
                &flow_cancel,
            )
            .await
            {
                return;
            }
        }

        loop {
            let next = tokio::select! {
                _ = flow_cancel.cancelled() => {
                    inner_stream.cancel_flow(&flow_id_owned, "Flow cancelled");
                    return;
                }
                _ = out_tx.closed() => {
                    inner_stream.cancel_flow(&flow_id_owned, "Client disconnected");
                    return;
                }
                frame = std::future::poll_fn(|cx| Pin::new(&mut upstream_body).poll_frame(cx)) => frame,
            };
            match next {
                None => break,
                Some(Err(err)) => {
                    let msg = err.to_string();
                    let _ = out_tx.send(Err(std::io::Error::other(msg.clone()))).await;
                    inner_stream.cancel_flow(&flow_id_owned, &msg);
                    return;
                }
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        if let Some(w) = acc.observe_chunk(&data) {
                            warning_text = Some(w.to_string());
                        }
                        let (p_now, e_now) = inner_stream.gates.current_pause_and_epoch();
                        if p_now || e_now != start_epoch {
                            ctx_owned.passthrough = true;
                        }
                        let bypassed = ctx_owned.bypass_rules(p_now);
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
                            return;
                        }
                    }
                }
            }
        }

        let ended_at = now_epoch_secs();
        timing_owned.response_end_s = Some(ended_at);
        let p = *pauses_owned.lock();
        timing_owned.paused_request_ms = ctx_owned.pauses.request_ms + p.request_ms;
        timing_owned.paused_response_ms = ctx_owned.pauses.response_ms + p.response_ms;

        let finalized_msg = acc.finalize(resp_owned.headers.clone(), resp_owned.status_code);
        let rec_opt = {
            let st = inner_stream.state.lock();
            st.records.get(&flow_id_owned).cloned()
        };
        if let Some(mut rec) = rec_opt {
            rec.state = "complete".to_string();
            rec.status_code = Some(resp_owned.status_code);
            rec.response = Some(finalized_msg);
            rec.timings = Some(compute_timings(&timing_owned));
            if let Some(w) = warning_text {
                rec.capture_warning = Some(w);
            }
            if !ctx_owned.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx_owned.applied_rules.clone());
            }
            if !ctx_owned.logs.is_empty() {
                rec.logs = Some(ctx_owned.logs.clone());
            }
            inner_stream.save_record_now(rec);
        }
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
    mut rule_resp: RuleResponse,
    body_bytes: Vec<u8>,
    timing_input: &mut TimingInput,
    pauses: &Arc<Mutex<PauseAccumulator>>,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Arc<ActiveFlowHandle>,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    rule_resp.body = Some(body_bytes);
    timing_input.response_end_s = Some(now_epoch_secs());

    let (rules_snap, rewrite_snap) = {
        let st = inner.state.lock();
        (st.rules.clone(), st.traffic_tools.rewrite_rules.clone())
    };
    let gates_clone = Arc::clone(&inner.gates);
    let pauses_clone = Arc::clone(pauses);
    let mut ctx_clone = ctx.clone();
    let mut req_clone = req.clone();
    let mut resp_opt = Some(rule_resp);

    let res = tokio::task::spawn_blocking(move || {
        let gate_handler = gates_clone.flow_gate_handler(pauses_clone);
        let script_exec: &dyn ScriptExecutor = gates_clone.script_bridge().as_ref();
        let out = execute_response_stage(
            &rules_snap,
            &rewrite_snap,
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
    let final_resp = res.2.unwrap_or_default();

    let p = *pauses.lock();
    timing_input.paused_request_ms = ctx.pauses.request_ms + p.request_ms;
    timing_input.paused_response_ms = ctx.pauses.response_ms + p.response_ms;
    let timings = if ctx.map_local_id.is_some() {
        None
    } else {
        Some(compute_timings(timing_input))
    };

    let (paused_now, epoch_now) = inner.gates.current_pause_and_epoch();
    if paused_now || epoch_now != start_epoch {
        ctx.passthrough = true;
    }
    let bypassed = ctx.bypass_rules(paused_now);
    {
        let rec_opt = {
            let st = inner.state.lock();
            st.records.get(flow_id).cloned()
        };
        if let Some(mut rec) = rec_opt {
            let mut msg = final_resp.to_http_message();
            if bypassed {
                msg.body_unavailable = Some(true);
                msg.body_unavailable_reason = Some(PAUSED_RESPONSE_REASON.to_string());
            }
            rec.state = "complete".to_string();
            rec.status_code = Some(final_resp.status_code);
            rec.response = Some(msg);
            rec.timings = timings;
            if !ctx.applied_rules.is_empty() {
                rec.applied_rules = Some(ctx.applied_rules.clone());
            }
            if !ctx.logs.is_empty() {
                rec.logs = Some(ctx.logs.clone());
            }
            inner.save_record_now(rec);
        }
    }

    let wire_bytes = Bytes::from(final_resp.body.unwrap_or_default());
    Ok(build_throttled_response(
        &inner,
        ctx,
        req,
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

    let mut up_resp = if is_https {
        let client_cfg = inner
            .tls
            .upstream_client_config(vec![b"http/1.1".to_vec()])
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let connector = TlsConnector::from(client_cfg);
        let server_name =
            upstream_server_name(&parts.host).map_err(|e| std::io::Error::other(e.to_string()))?;
        let tls_stream = connector
            .connect(server_name, tcp_stream)
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
            .preserve_header_case(true)
            .handshake(TokioIo::new(tls_stream))
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        sender
            .send_request(up_req)
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
    } else {
        let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
            .preserve_header_case(true)
            .handshake(TokioIo::new(tcp_stream))
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
        sender
            .send_request(up_req)
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?
    };

    let status = up_resp.status();
    let resp_headers = extract_headers(up_resp.headers());

    if !passthrough {
        let rec_opt = {
            let st = inner.state.lock();
            st.records.get(&flow_id).cloned()
        };
        if let Some(mut rec) = rec_opt {
            rec.state = "complete".to_string();
            rec.status_code = Some(status.as_u16());
            rec.response = Some(HttpMessage {
                headers: resp_headers.clone(),
                status_code: Some(status.as_u16()),
                ..Default::default()
            });
            inner.save_record_now(rec);
        }
    }

    if status == StatusCode::SWITCHING_PROTOCOLS
        && let Some(c_upg) = client_upgrade
    {
        let u_upg = hyper::upgrade::on(&mut up_resp);
        tokio::spawn(async move {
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

async fn forward_passthrough_upstream_stream(
    inner: Arc<ProxyInner>,
    conn_id: &str,
    client_ip: &str,
    client_port: u16,
    req: &RuleRequest,
    body: ProxyBoxBody,
    _conn_cancel: CancellationToken,
) -> Result<Response<ProxyBoxBody>, std::io::Error> {
    let parts = parse_url_parts(&req.url).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid request URL")
    })?;
    let resp = match send_upstream(
        &inner,
        conn_id,
        client_ip,
        client_port,
        req,
        &parts,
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
) -> Result<(), String> {
    if parse_address(client_ip).is_some_and(|ip| ip.is_loopback()) {
        return Ok(());
    }
    let resolved = resolve_host_ips(host, port).await;
    let (res, prune, revision) = {
        let mut st = inner.state.lock();
        let mgmt_port = st.management_port;
        let mut settings_copy = st.settings.clone();
        let (res, prune) = st.lan_guard.check_flow_with_prune(
            &mut settings_copy,
            mgmt_port,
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
        resolve_upstream_dial(inner, conn_id, client_ip, client_port, host, port).await?;
    connect_upstream_dial(inner, client_ip, host, port, &addr_str).await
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
) -> Result<String, String> {
    let mut dial_host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let is_loopback = parse_address(client_ip).is_some_and(|ip| ip.is_loopback());
    let proxy_port = {
        let listen_port = inner
            .listen_addr_cache
            .lock()
            .map(|a| a.port())
            .unwrap_or(0);
        let cfg_port = inner.state.lock().settings.proxy_port;
        if cfg_port > 0 { cfg_port } else { listen_port }
    };

    if is_loopback
        && dial_host == "10.0.2.2"
        && inner
            .attribution
            .check_android_alias_route(inner, conn_id, client_ip, client_port, proxy_port)
            .await
    {
        dial_host = "127.0.0.1".to_string();
    }

    if is_lan_client_addr(client_ip) {
        check_lan_flow_async(inner, client_ip, host, port).await?;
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
) -> Result<(TcpStream, IpAddr), String> {
    let stream = TcpStream::connect(addr_str)
        .await
        .map_err(|e| format!("Upstream connect failed ({addr_str}): {e}"))?;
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
    check_upstream_peer(inner, client_ip, host, port, peer_ip)?;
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
) -> Result<(), String> {
    if is_lan_client_addr(client_ip) {
        let st = inner.state.lock();
        if let Some(reason) = st.lan_guard.check_connected_peer(
            &st.settings,
            st.management_port,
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
    let dial = resolve_upstream_dial(
        inner,
        conn_id,
        client_ip,
        client_port,
        &parts.host,
        parts.port,
    )
    .await
    .map_err(UpstreamFailure::Connect)?;
    let key = UpstreamKey {
        tls: is_https,
        dial: dial.clone(),
        host: parts.host.to_ascii_lowercase(),
        alpn: UPSTREAM_ALPN,
    };
    let pool = inner.upstream_pools.get(conn_id);

    if let Some((mut sender, peer_ip)) = pool.as_ref().and_then(|p| p.checkout(&key)) {
        check_upstream_peer(inner, client_ip, &parts.host, parts.port, peer_ip)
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
    let (tcp_stream, peer_ip) =
        connect_upstream_dial(inner, client_ip, &parts.host, parts.port, &dial)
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
        let tls_stream = TlsConnector::from(client_cfg)
            .connect(server_name, tcp_stream)
            .await
            .map_err(|e| UpstreamFailure::Tls(e.to_string()))?;
        if let Some(t) = timing.as_deref_mut() {
            t.tls_setup_s = Some(now_epoch_secs());
        }
        if tls_stream.get_ref().1.alpn_protocol() == Some(b"h2".as_slice()) {
            let (sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new())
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
        let lower = k.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection"
                | "proxy-connection"
                | "keep-alive"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
        ) {
            continue;
        }
        if lower == "host" {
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
    mut pause_rx: watch::Receiver<(bool, u64)>,
    start_epoch: u64,
    cancel: CancellationToken,
) -> ProxyBoxBody {
    if bytes.is_empty() {
        return empty_box_body();
    }
    if bypassed || upload_kbps == 0 {
        return full_box_body(bytes);
    }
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

fn build_streamed_upload_body(
    prefix: Vec<u8>,
    mut rest: Incoming,
    upload_kbps: u64,
    bypassed: bool,
    mut pause_rx: watch::Receiver<(bool, u64)>,
    start_epoch: u64,
    cancel: CancellationToken,
) -> ProxyBoxBody {
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
    tokio::spawn(async move {
        if !prefix.is_empty()
            && !send_throttled_bytes(
                &tx,
                Bytes::from(prefix),
                upload_kbps,
                bypassed.into(),
                &mut pause_rx,
                start_epoch,
                &cancel,
            )
            .await
        {
            return;
        }
        while let Some(frame_res) =
            std::future::poll_fn(|cx| Pin::new(&mut rest).poll_frame(cx)).await
        {
            match frame_res {
                Ok(frame) => match frame.into_data() {
                    Ok(data) => {
                        if !data.is_empty()
                            && !send_throttled_bytes(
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
                            break;
                        }
                    }
                    Err(other_frame) => {
                        if tx.send(Ok(other_frame)).await.is_err() {
                            break;
                        }
                    }
                },
                Err(err) => {
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    break;
                }
            }
        }
    });
    receiver_to_box_body(rx)
}

#[allow(clippy::too_many_arguments)]
fn build_throttled_response(
    inner: &ProxyInner,
    ctx: &FlowRuleContext,
    req: &RuleRequest,
    status_code: u16,
    headers: &[(String, String)],
    body_bytes: Bytes,
    start_epoch: u64,
    flow_cancel: CancellationToken,
    flow_handle: Option<Arc<ActiveFlowHandle>>,
) -> Response<ProxyBoxBody> {
    let (download_kbps, bypassed) = {
        let st = inner.state.lock();
        let paused = st.settings.capture_paused;
        let rate = network_for(&st.traffic_tools.network, paused, ctx, &req.host())
            .map(|n| n.download_kbps)
            .unwrap_or(0);
        (rate, ctx.bypass_rules(paused))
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
    map.iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|val| (k.as_str().to_string(), val.to_string()))
        })
        .collect()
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
) -> Option<String> {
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
        if let Some(rest) = auth.strip_prefix('[') {
            let end = rest.find(']')?;
            let h = rest[..end].to_string();
            let p = rest[end + 1..]
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(default_port);
            (h, p)
        } else if let Some((h, p_str)) = auth.rsplit_once(':')
            && let Ok(p) = p_str.parse::<u16>()
        {
            (h.to_string(), p)
        } else {
            (auth, default_port)
        }
    } else if let Some((h, p)) = connect_target {
        (h.clone(), *p)
    } else {
        return None;
    };

    let path = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    Some(format_url_parts(&UrlParts {
        scheme,
        host,
        port,
        path,
    }))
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

async fn collect_body_bounded(
    mut body: Incoming,
    cap: usize,
) -> Result<(Vec<u8>, bool), std::io::Error> {
    let mut out = Vec::new();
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
    let mut out = Vec::new();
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
