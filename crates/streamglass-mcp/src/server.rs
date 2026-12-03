//! Streamable HTTP `/mcp` server on loopback `127.0.0.1` (`electron/mcp-server.mjs` 1-to-1 port).
//!
//! Enforces:
//! - Loopback `Host` (`127.0.0.1:<port>` / `localhost:<port>`) and zero-`Origin` rejection (403)
//! - Constant-time `Authorization: Bearer <token>` (401)
//! - In-flight request limit (64 -> 503) and 256 KiB JSON body limit (413/415/400)
//! - Stateful `Mcp-Session-Id` sessions capped at 16 (503) with 5-minute idle sweep
//! - Per-session pending JSON-RPC request cap (8) & duplicate request-ID rejection (-32000)
//! - `POST /mcp` (JSON & SSE responses), `GET /mcp` (session SSE stream), `DELETE /mcp`

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::Stream;
use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_core::EngineState;
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::approvals::DenyAllApprovalBroker;
use crate::config::{self, ConfigError, DEFAULT_MCP_PORT};
use crate::diagnostics;
use crate::tools::{
    McpContext, NotifyFn, ToolCallExtra, ToolDispatchError, ToolNotification, ToolRegistry,
};

/// Maximum concurrent stateful MCP sessions (`Mcp-Session-Id`).
pub const MAX_SESSIONS: usize = 16;
/// Maximum concurrent in-flight HTTP requests accepted by the MCP listener.
pub const MAX_REQUESTS: usize = 64;
/// Maximum concurrent pending JSON-RPC requests allowed per session.
pub const MAX_PENDING: usize = 8;
/// Idle duration after which an inactive MCP session is swept and cancelled.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Interval between background idle-session cleanup sweeps.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(30);
/// Maximum JSON request body size accepted by `POST /mcp` (256 KiB).
pub const MAX_BODY_BYTES: usize = 256 * 1024;
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// Errors returned when starting or configuring [`McpServer`].
#[derive(Debug, Error)]
pub enum McpServerError {
    #[error("{0}")]
    Config(#[from] ConfigError),
    #[error("Failed to bind MCP listener on 127.0.0.1:{port}: {source}")]
    Bind {
        port: u16,
        #[source]
        source: io::Error,
    },
}

/// Startup options for [`McpServer::start`].
#[derive(Clone, Debug)]
pub struct McpServerOptions {
    pub port: u16,
    pub auth_token: String,
    pub context: McpContext,
    pub idle_timeout: Duration,
    pub sweep_interval: Duration,
}

impl McpServerOptions {
    /// Construct startup options for [`McpServer::start`] with default port and timeouts.
    #[must_use]
    pub fn new(auth_token: &str, context: McpContext) -> Self {
        Self {
            port: DEFAULT_MCP_PORT,
            auth_token: auth_token.to_string(),
            context,
            idle_timeout: IDLE_TIMEOUT,
            sweep_interval: SWEEP_INTERVAL,
        }
    }

    /// Override the loopback TCP port bound by [`McpServer::start`] (pass `0` for an ephemeral
    /// port).
    #[must_use]
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }
}

struct SessionEntry {
    last_active: Instant,
    pending: HashSet<String>,
    cancel: CancellationToken,
    sse_tx: broadcast::Sender<String>,
}

struct ServerInner {
    port: u16,
    expected_auth: Vec<u8>,
    context: McpContext,
    registry: ToolRegistry,
    sessions: Mutex<HashMap<String, Arc<Mutex<SessionEntry>>>>,
    active_requests: AtomicUsize,
    closing: AtomicBool,
    idle_timeout: Duration,
}

impl ServerInner {
    fn touch_and_remove_idle(&self) {
        let now = Instant::now();
        let expired: Vec<(String, Arc<Mutex<SessionEntry>>)> = {
            let mut map = self.sessions.lock();
            let mut stale = Vec::new();
            map.retain(|id, entry| {
                let is_idle = now.duration_since(entry.lock().last_active) >= self.idle_timeout;
                if is_idle {
                    stale.push((id.clone(), Arc::clone(entry)));
                    false
                } else {
                    true
                }
            });
            stale
        };
        for (_, entry) in expired {
            entry.lock().cancel.cancel();
        }
    }

    fn close_all_sessions(&self) {
        let drained: Vec<Arc<Mutex<SessionEntry>>> = {
            let mut map = self.sessions.lock();
            map.drain().map(|(_, e)| e).collect()
        };
        for entry in drained {
            entry.lock().cancel.cancel();
        }
    }
}

/// Running Streamable HTTP MCP server handle (`electron/mcp-server.mjs`).
pub struct McpServer {
    inner: Arc<ServerInner>,
    shutdown: CancellationToken,
    server_task: Mutex<Option<JoinHandle<()>>>,
    sweep_task: Mutex<Option<JoinHandle<()>>>,
    close_once: AsyncMutex<bool>,
}

impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServer")
            .field("port", &self.inner.port)
            .field("session_count", &self.inner.sessions.lock().len())
            .finish()
    }
}

impl McpServer {
    /// Validate `auth_token`, bind `127.0.0.1:<port>`, and start serving `/mcp`.
    pub async fn start(opts: McpServerOptions) -> Result<Self, McpServerError> {
        config::validate_auth_token(&opts.auth_token)?;
        let listener = TcpListener::bind(("127.0.0.1", opts.port))
            .await
            .map_err(|source| McpServerError::Bind {
                port: opts.port,
                source,
            })?;
        let actual_port = listener
            .local_addr()
            .map_err(|source| McpServerError::Bind {
                port: opts.port,
                source,
            })?
            .port();

        let has_workspaces = opts.context.workspaces.is_some();
        let registry = ToolRegistry::build(has_workspaces);
        let expected_auth = format!("Bearer {}", opts.auth_token).into_bytes();

        let inner = Arc::new(ServerInner {
            port: actual_port,
            expected_auth,
            context: opts.context,
            registry,
            sessions: Mutex::new(HashMap::new()),
            active_requests: AtomicUsize::new(0),
            closing: AtomicBool::new(false),
            idle_timeout: opts.idle_timeout,
        });

        let shutdown = CancellationToken::new();
        let router = build_router(Arc::clone(&inner));

        let shutdown_serve = shutdown.clone();
        let server_task = tokio::spawn(async move {
            let svc = axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                shutdown_serve.cancelled().await;
            });
            let _ = svc.await;
        });

        let inner_sweep = Arc::clone(&inner);
        let shutdown_sweep = shutdown.clone();
        let sweep_interval = opts.sweep_interval;
        let sweep_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(sweep_interval);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        inner_sweep.touch_and_remove_idle();
                    }
                    _ = shutdown_sweep.cancelled() => break,
                }
            }
        });

        Ok(Self {
            inner,
            shutdown,
            server_task: Mutex::new(Some(server_task)),
            sweep_task: Mutex::new(Some(sweep_task)),
            close_once: AsyncMutex::new(false),
        })
    }

    /// Return the bound loopback TCP port.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.inner.port
    }

    /// Return the full loopback `/mcp` HTTP URL.
    #[must_use]
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.inner.port)
    }

    /// Return the number of currently active MCP sessions.
    #[must_use]
    pub fn session_count(&self) -> usize {
        self.inner.sessions.lock().len()
    }

    /// Gracefully and idempotently shut down the listener, abort active watches, and clear
    /// sessions.
    pub async fn close(&self) {
        let mut done = self.close_once.lock().await;
        if *done {
            return;
        }
        *done = true;

        self.inner.closing.store(true, Ordering::Release);
        self.shutdown.cancel();
        self.inner.close_all_sessions();

        let sweep = self.sweep_task.lock().take();
        if let Some(h) = sweep {
            h.abort();
            let _ = h.await;
        }
        let srv = self.server_task.lock().take();
        if let Some(h) = srv {
            let _ = tokio::time::timeout(Duration::from_secs(2), h).await;
        }
    }
}

/// Build an Axum [`Router`] mounting the Streamable HTTP MCP handler for a given [`McpContext`].
///
/// Useful for embedding or signature verification; for full listener lifecycle with port/host
/// binding and idle session sweeping, use [`McpServer::start`].
#[must_use]
pub fn mcp_router_with_context(port: u16, auth_token: &str, context: McpContext) -> Router {
    let has_workspaces = context.workspaces.is_some();
    let expected_auth = format!("Bearer {auth_token}").into_bytes();
    let inner = Arc::new(ServerInner {
        port,
        expected_auth,
        context,
        registry: ToolRegistry::build(has_workspaces),
        sessions: Mutex::new(HashMap::new()),
        active_requests: AtomicUsize::new(0),
        closing: AtomicBool::new(false),
        idle_timeout: IDLE_TIMEOUT,
    });
    build_router(inner)
}

/// Build a default Axum router mounting `/mcp` over an isolated in-memory engine state
/// (used by `streamglass-app` wiring checks; live apps use [`McpServer::start`]).
///
/// # Panics
///
/// Panics if opening the in-memory `EngineState` fails.
#[must_use]
pub fn mcp_router() -> Router {
    let engine = EngineState::open_in_memory(streamglass_core::DEFAULT_MANAGEMENT_PORT)
        .expect("in-memory engine state");
    let shared_state = Arc::new(Mutex::new(engine));
    let ctx = McpContext::new(shared_state, None, None, Arc::new(DenyAllApprovalBroker));
    mcp_router_with_context(DEFAULT_MCP_PORT, &config::generate_mcp_token(), ctx)
}

fn build_router(inner: Arc<ServerInner>) -> Router {
    Router::new().fallback(handle_request).with_state(inner)
}

struct ActiveRequestGuard {
    counter: Arc<ServerInner>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.counter.active_requests.fetch_sub(1, Ordering::AcqRel);
    }
}

struct PendingRpcGuard {
    session: Arc<Mutex<SessionEntry>>,
    id_key: String,
}

impl Drop for PendingRpcGuard {
    fn drop(&mut self) {
        let mut s = self.session.lock();
        s.pending.remove(&self.id_key);
        s.last_active = Instant::now();
    }
}

fn json_error_response(status: StatusCode, message: &str) -> Response {
    let body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "error": { "code": -32000, "message": message },
        "id": null
    }))
    .unwrap_or_default();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn json_ok_response(payload: &Value, session_id: Option<&str>) -> Response {
    let body = serde_json::to_vec(payload).unwrap_or_default();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(sid) = session_id
        && let Ok(hv) = HeaderValue::from_str(sid)
    {
        resp.headers_mut().insert("mcp-session-id", hv);
    }
    resp
}

fn check_origin_and_host(headers: &HeaderMap, port: u16) -> bool {
    if headers.contains_key(header::ORIGIN) {
        return false;
    }
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

fn check_bearer_auth(headers: &HeaderMap, expected: &[u8]) -> bool {
    let received = headers
        .get(header::AUTHORIZATION)
        .map(|v| v.as_bytes())
        .unwrap_or(&[]);
    received.len() == expected.len() && bool::from(received.ct_eq(expected))
}

async fn read_json_body(
    headers: &HeaderMap,
    body: Body,
) -> Result<Value, (StatusCode, &'static str)> {
    use futures_util::StreamExt as _;

    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .unwrap_or("");
    if !ct.eq_ignore_ascii_case("application/json") {
        return Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Expected application/json",
        ));
    }

    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk: Bytes = chunk_res.map_err(|_| (StatusCode::BAD_REQUEST, "Invalid JSON"))?;
        if buf.len() + chunk.len() > MAX_BODY_BYTES {
            return Err((StatusCode::PAYLOAD_TOO_LARGE, "Request too large"));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|_| (StatusCode::BAD_REQUEST, "Invalid JSON"))
}

fn is_initialize_request(body: &Value) -> bool {
    body.as_object()
        .is_some_and(|obj| obj.get("method").and_then(Value::as_str) == Some("initialize"))
}

fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("text/event-stream"))
}

fn canonical_rpc_id(id: &Value) -> String {
    serde_json::to_string(id).unwrap_or_else(|_| "null".to_string())
}

async fn handle_request(State(inner): State<Arc<ServerInner>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();

    // 1. Origin / Host check
    if !check_origin_and_host(&parts.headers, inner.port) {
        return json_error_response(
            StatusCode::FORBIDDEN,
            "Only local non-browser clients are allowed",
        );
    }

    // 2. Bearer auth check (constant-time, before path check)
    if !check_bearer_auth(&parts.headers, &inner.expected_auth) {
        return json_error_response(StatusCode::UNAUTHORIZED, "Bearer authentication required");
    }

    // 3. Busy / closing check
    if inner.closing.load(Ordering::Acquire) {
        return json_error_response(StatusCode::SERVICE_UNAVAILABLE, "MCP listener is busy");
    }
    let prev = inner.active_requests.fetch_add(1, Ordering::AcqRel);
    let _req_guard = ActiveRequestGuard {
        counter: Arc::clone(&inner),
    };
    if prev >= MAX_REQUESTS {
        return json_error_response(StatusCode::SERVICE_UNAVAILABLE, "MCP listener is busy");
    }

    // 4. Path check
    if parts.uri.path() != "/mcp" {
        return json_error_response(StatusCode::NOT_FOUND, "Endpoint not found");
    }

    // 5. Method check
    if !matches!(parts.method, Method::GET | Method::POST | Method::DELETE) {
        return json_error_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
    }

    // 6. Body check (POST only)
    let parsed_body = if parts.method == Method::POST {
        match read_json_body(&parts.headers, body).await {
            Ok(v) => Some(v),
            Err((status, msg)) => return json_error_response(status, msg),
        }
    } else {
        None
    };

    // 7. Session resolution / creation
    let header_session_id = parts
        .headers
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let (session_id, session) = if header_session_id.is_none()
        && parts.method == Method::POST
        && parsed_body.as_ref().is_some_and(is_initialize_request)
    {
        let sid = Uuid::new_v4().to_string();
        let mut sessions = inner.sessions.lock();
        if inner.closing.load(Ordering::Acquire) {
            return json_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "MCP listener is shutting down",
            );
        }
        if sessions.len() >= MAX_SESSIONS {
            return json_error_response(StatusCode::SERVICE_UNAVAILABLE, "Too many MCP sessions");
        }
        let (sse_tx, _) = broadcast::channel(64);
        let entry = Arc::new(Mutex::new(SessionEntry {
            last_active: Instant::now(),
            pending: HashSet::new(),
            cancel: CancellationToken::new(),
            sse_tx,
        }));
        sessions.insert(sid.clone(), Arc::clone(&entry));
        (sid, entry)
    } else {
        let Some(sid) = header_session_id else {
            return json_error_response(StatusCode::BAD_REQUEST, "Valid MCP session required");
        };
        let found = inner.sessions.lock().get(&sid).cloned();
        let Some(entry) = found else {
            return json_error_response(StatusCode::NOT_FOUND, "Valid MCP session required");
        };
        entry.lock().last_active = Instant::now();
        (sid, entry)
    };

    // 8. Dispatch by HTTP method
    match (&parts.method, parsed_body) {
        (&Method::DELETE, _) => {
            if let Some(removed) = inner.sessions.lock().remove(&session_id) {
                removed.lock().cancel.cancel();
            }
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp
        }
        (&Method::GET, _) => handle_get_sse(session_id, session),
        (&Method::POST, Some(body_val)) => {
            let use_sse = accepts_event_stream(&parts.headers);
            handle_post_rpc(inner, session_id, session, body_val, use_sse).await
        }
        _ => json_error_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed"),
    }
}

fn handle_get_sse(session_id: String, session: Arc<Mutex<SessionEntry>>) -> Response {
    let (mut rx, cancel) = {
        let s = session.lock();
        (s.sse_tx.subscribe(), s.cancel.clone())
    };
    let stream = async_stream_channel(cancel, move |tx| async move {
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                res = rx.recv() => match res {
                    Ok(msg) => {
                        if tx
                            .send(Ok(Event::default().event("message").data(msg)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });

    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(hv) = HeaderValue::from_str(&session_id) {
        resp.headers_mut().insert("mcp-session-id", hv);
    }
    resp
}

fn async_stream_channel<F, Fut>(
    cancel: CancellationToken,
    f: F,
) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static
where
    F: FnOnce(mpsc::Sender<Result<Event, Infallible>>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    tokio::spawn(async move {
        tokio::select! {
            _ = f(tx) => {}
            _ = cancel.cancelled() => {}
        }
    });
    ReceiverStream {
        rx,
        cancel_on_drop: None,
    }
}

struct ReceiverStream {
    rx: mpsc::Receiver<Result<Event, Infallible>>,
    cancel_on_drop: Option<CancellationToken>,
}

impl Drop for ReceiverStream {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel_on_drop {
            cancel.cancel();
        }
    }
}

impl Stream for ReceiverStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

fn accepted_response(session_id: &str) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::ACCEPTED;
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(hv) = HeaderValue::from_str(session_id) {
        resp.headers_mut().insert("mcp-session-id", hv);
    }
    resp
}

async fn handle_post_rpc(
    inner: Arc<ServerInner>,
    session_id: String,
    session: Arc<Mutex<SessionEntry>>,
    body: Value,
    use_sse: bool,
) -> Response {
    let Some(obj) = body.as_object() else {
        return json_error_response(StatusCode::BAD_REQUEST, "Invalid JSON-RPC message");
    };

    let has_id = obj.contains_key("id");
    let method = obj
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);

    // Notification or client response (no response body expected -> 202 Accepted)
    match (has_id, method) {
        (false, Some(_notif_method)) => accepted_response(&session_id),
        (true, None) => {
            // Streamglass does not track server-to-client requests in `session.pending`,
            // so client-supplied JSON-RPC responses must not evict active server-bound IDs.
            session.lock().last_active = Instant::now();
            accepted_response(&session_id)
        }
        (false, None) => json_error_response(StatusCode::BAD_REQUEST, "Invalid JSON-RPC message"),
        (true, Some(method)) => {
            let id_val = obj.get("id").cloned().unwrap_or(Value::Null);
            let id_key = canonical_rpc_id(&id_val);
            let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

            // Enforce per-session pending cap (8) & duplicate request id rejection
            {
                let mut s = session.lock();
                if s.pending.len() >= MAX_PENDING || s.pending.contains(&id_key) {
                    let err_payload = json!({
                        "jsonrpc": "2.0",
                        "id": id_val,
                        "error": {
                            "code": -32000,
                            "message": "Too many pending requests or duplicate request id"
                        }
                    });
                    return json_ok_response(&err_payload, Some(&session_id));
                }
                s.pending.insert(id_key.clone());
                s.last_active = Instant::now();
            }

            let pending_guard = PendingRpcGuard {
                session: Arc::clone(&session),
                id_key,
            };

            if method == "tools/call" && use_sse {
                let tool_name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if tool_name == "watch_sse_events" {
                    return handle_streaming_tool_call(
                        inner,
                        session_id,
                        session,
                        pending_guard,
                        id_val,
                        params,
                    );
                }
            }

            let rpc_resp = execute_rpc(inner, session, id_val, &method, params, None).await;
            drop(pending_guard);
            json_ok_response(&rpc_resp, Some(&session_id))
        }
    }
}

fn handle_streaming_tool_call(
    inner: Arc<ServerInner>,
    session_id: String,
    session: Arc<Mutex<SessionEntry>>,
    pending_guard: PendingRpcGuard,
    id_val: Value,
    params: Value,
) -> Response {
    let cancel = session.lock().cancel.child_token();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    let tx_notif = tx.clone();
    let notify: NotifyFn = Arc::new(move |notif: ToolNotification| {
        let tx_n = tx_notif.clone();
        Box::pin(async move {
            let msg = json!({
                "jsonrpc": "2.0",
                "method": notif.method,
                "params": notif.params,
            });
            let data = serde_json::to_string(&msg).map_err(|e| e.to_string())?;
            tx_n.send(Ok(Event::default().event("message").data(data)))
                .await
                .map_err(|_| "SSE stream closed".to_string())
        })
    });

    let cancel_task = cancel.clone();
    tokio::spawn(async move {
        let _guard = pending_guard;
        let rpc_resp = execute_rpc(
            inner,
            session,
            id_val,
            "tools/call",
            params,
            Some((cancel_task, notify)),
        )
        .await;
        if let Ok(data) = serde_json::to_string(&rpc_resp) {
            let _ = tx
                .send(Ok(Event::default().event("message").data(data)))
                .await;
        }
    });

    let mut resp = Sse::new(ReceiverStream {
        rx,
        cancel_on_drop: Some(cancel),
    })
    .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
    .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Ok(hv) = HeaderValue::from_str(&session_id) {
        resp.headers_mut().insert("mcp-session-id", hv);
    }
    resp
}

async fn execute_rpc(
    inner: Arc<ServerInner>,
    session: Arc<Mutex<SessionEntry>>,
    id_val: Value,
    method: &str,
    params: Value,
    streaming: Option<(CancellationToken, NotifyFn)>,
) -> Value {
    match method {
        "initialize" => {
            let requested_proto = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": {
                    "protocolVersion": requested_proto,
                    "capabilities": {
                        "logging": {},
                        "tools": {}
                    },
                    "serverInfo": {
                        "name": "streamglass",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": diagnostics::TROUBLESHOOTING_INSTRUCTIONS
                }
            })
        }
        "ping" => json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        }),
        "tools/list" => {
            let tools = inner.registry.list();
            json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": {
                    "tools": tools
                }
            })
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "error": { "code": -32602, "message": "Missing tool name" }
                });
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let progress_token = params
                .get("_meta")
                .and_then(|m| m.get("progressToken"))
                .cloned();

            let (cancel, notify): (CancellationToken, NotifyFn) = match streaming {
                Some((c, n)) => (c, n),
                None => {
                    let s = session.lock();
                    let cancel = s.cancel.child_token();
                    let sse_tx = s.sse_tx.clone();
                    drop(s);
                    let n: NotifyFn = Arc::new(move |notif: ToolNotification| {
                        let tx = sse_tx.clone();
                        Box::pin(async move {
                            let msg = json!({
                                "jsonrpc": "2.0",
                                "method": notif.method,
                                "params": notif.params,
                            });
                            if let Ok(data) = serde_json::to_string(&msg) {
                                let _ = tx.send(data);
                            }
                            Ok(())
                        })
                    });
                    (cancel, n)
                }
            };

            let extra = ToolCallExtra {
                progress_token,
                cancel,
                notify: Some(notify),
            };
            match inner
                .registry
                .call(&inner.context, name, arguments, extra)
                .await
            {
                Ok(out) => json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "result": out
                }),
                Err(ToolDispatchError::InvalidParams(msg)) => json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "error": { "code": -32602, "message": msg }
                }),
                Err(ToolDispatchError::ToolError(msg)) => json!({
                    "jsonrpc": "2.0",
                    "id": id_val,
                    "error": { "code": -32000, "message": msg }
                }),
            }
        }
        other => json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": { "code": -32601, "message": format!("Method '{other}' not found") }
        }),
    }
}
