//! Request-path fast paths: the lock-free pause switch, shared rule snapshots, no-op stage
//! skipping and large-body capture. Every case uses synthetic traffic only.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use http::{Method, Request, Response};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::SendRequest;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto as server_auto;
use parking_lot::Mutex;
use streamglass_core::{
    BlockRule, CaptureRecord, EngineState, Rule, RuleRequest, RuleResponse, ScenarioConfig,
    SettingsUpdate, TrafficRulesConfig, body_summary,
};
use streamglass_proxy::{ProxyConfig, ProxyEvent, ProxyRuntime, SharedProxyState};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

type BoxedBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-fastpath-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_proxy(dir: &TempDir) -> (ProxyRuntime, SharedProxyState) {
    let mut engine = EngineState::open(&dir.path, 47821, None).expect("open engine state");
    engine.settings.listen_host = "127.0.0.1".to_string();
    engine.settings.proxy_port = 0;
    engine.settings.proxy_enabled = true;
    let state: SharedProxyState = Arc::new(Mutex::new(engine));
    let cfg = ProxyConfig::new(dir.path.join("mitmproxy"));
    let proxy = ProxyRuntime::with_config(Arc::clone(&state), cfg).expect("create proxy");
    (proxy, state)
}

fn boxed(bytes: impl Into<Bytes>) -> BoxedBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

async fn spawn_origin<F, Fut>(handler: F) -> SocketAddr
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Response<BoxedBody>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let h2 = Arc::clone(&h);
                    async move { Ok::<_, std::io::Error>(h2(req).await) }
                });
                let _ = server_auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    addr
}

/// A keep-alive client connection to the proxy, so later requests reuse one accepted connection.
struct KeepAliveClient {
    sender: SendRequest<BoxedBody>,
}

struct Reply {
    status: u16,
    body: Bytes,
}

impl KeepAliveClient {
    async fn connect(proxy_addr: SocketAddr) -> Self {
        let stream = TcpStream::connect(proxy_addr).await.unwrap();
        let (sender, conn) = hyper::client::conn::http1::Builder::new()
            .handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Self { sender }
    }

    async fn send(
        &mut self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: impl Into<Bytes>,
    ) -> Reply {
        let mut builder = Request::builder().method(method).uri(url);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let resp = self
            .sender
            .send_request(builder.body(boxed(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        Reply { status, body }
    }

    async fn get(&mut self, url: &str) -> Reply {
        self.send(Method::GET, url, &[], Bytes::new()).await
    }
}

async fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pred()
}

async fn wait_for_complete(state: &SharedProxyState, count: usize) -> Vec<CaptureRecord> {
    assert!(
        wait_until(Duration::from_secs(5), || {
            let st = state.lock();
            st.records.len() >= count && st.records.values().all(|r| r.state == "complete")
        })
        .await,
        "expected {count} complete captures, got {:?}",
        state
            .lock()
            .records
            .values()
            .map(|r| (r.url.clone(), r.state.clone()))
            .collect::<Vec<_>>()
    );
    let st = state.lock();
    let mut records: Vec<CaptureRecord> = st.records.values().cloned().collect();
    records.sort_by(|a, b| a.started_at.total_cmp(&b.started_at));
    records
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(bytes).unwrap();
    enc.finish().unwrap()
}

/// Deterministic bytes that are not valid UTF-8, so base64 and lossy previews both matter.
fn binary_payload(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i * 131 + i / 251) % 256) as u8)
        .collect()
}

fn block_rule(pattern: &str, status: u16) -> BlockRule {
    BlockRule {
        id: "blk".into(),
        name: "Block".into(),
        enabled: true,
        method: "*".into(),
        pattern: pattern.into(),
        group: None,
        action: "respond".into(),
        status_code: status,
        body: Some("blocked-by-rule".into()),
    }
}

// ---------------------------------------------------------------------------
// Lock-free pause switch
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_and_resume_apply_to_the_next_request_without_the_engine_lock() {
    let origin = spawn_origin(|_req| async move {
        Response::builder()
            .status(200)
            .header("content-type", "text/plain")
            .body(boxed("origin"))
            .unwrap()
    })
    .await;
    let dir = TempDir::new("pause");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let url = format!("http://127.0.0.1:{}/item", origin.port());

    // One kept-alive client connection: accepting a connection takes the engine lock, requests
    // on it must not.
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let reply = client.get(&url).await;
    assert_eq!((reply.status, &reply.body[..]), (200, &b"origin"[..]));
    assert_eq!(wait_for_complete(&state, 1).await.len(), 1);

    // Pausing is visible to the very next request, which passes through uncaptured.
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(state.lock().published().pause_and_epoch(), (true, 1));

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let held = Arc::clone(&state);
    let holder = std::thread::spawn(move || {
        let _engine = held.lock();
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    locked_rx.recv().unwrap();
    let paused_reply = tokio::time::timeout(Duration::from_secs(3), client.get(&url)).await;
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    let paused_reply =
        paused_reply.expect("a paused pass-through request must not wait on the engine lock");
    assert_eq!(
        (paused_reply.status, &paused_reply.body[..]),
        (200, &b"origin"[..])
    );
    assert_eq!(
        state.lock().records.len(),
        1,
        "paused traffic is not captured"
    );

    // Resuming is also visible to the next request, which is captured again.
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(state.lock().published().pause_and_epoch(), (false, 1));
    let reply = client.get(&url).await;
    assert_eq!(reply.status, 200);
    assert_eq!(wait_for_complete(&state, 2).await.len(), 2);

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// Shared rule snapshots
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_snapshot_updates_are_seen_by_the_next_request() {
    let origin = spawn_origin(|_req| async move {
        Response::builder()
            .status(200)
            .body(boxed("origin"))
            .unwrap()
    })
    .await;
    let dir = TempDir::new("snapshot");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let blocked_url = format!("http://127.0.0.1:{}/blocked", origin.port());
    let open_url = format!("http://127.0.0.1:{}/open", origin.port());
    let mut client = KeepAliveClient::connect(proxy_addr).await;

    assert_eq!(client.get(&blocked_url).await.status, 200);

    // The production mutator path publishes the new snapshot.
    {
        let mut st = state.lock();
        let revision = st.traffic_tools_revision;
        let config = TrafficRulesConfig {
            block_rules: vec![block_rule("*/blocked*", 451)],
            ..Default::default()
        };
        st.put_traffic_tools(Some(revision), config).unwrap();
    }
    let reply = client.get(&blocked_url).await;
    assert_eq!(
        (reply.status, &reply.body[..]),
        (451, &b"blocked-by-rule"[..])
    );
    assert_eq!(
        client.get(&open_url).await.status,
        200,
        "other URLs are not blocked"
    );

    // A direct edit followed by `changed(None)` is published too.
    {
        let mut st = state.lock();
        st.traffic_tools.block_rules.clear();
        st.changed(None);
    }
    assert_eq!(client.get(&blocked_url).await.status, 200);

    // Scenario edits go through the same snapshot.
    {
        let mut st = state.lock();
        st.put_scenarios(vec![ScenarioConfig {
            id: "once".into(),
            name: "Fail once".into(),
            pattern: "*/scenario*".into(),
            method: "*".into(),
            enabled: true,
            action: "http-error-once".into(),
            event_count: 1,
            delay_ms: 1000,
            status_code: 503,
        }])
        .unwrap();
    }
    let scenario_url = format!("http://127.0.0.1:{}/scenario", origin.port());
    assert_eq!(client.get(&scenario_url).await.status, 503);
    assert_eq!(
        client.get(&scenario_url).await.status,
        200,
        "the scenario fires once"
    );

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// No-op stage skipping keeps the captured record identical
// ---------------------------------------------------------------------------

fn pass_through_rule() -> Rule {
    Rule {
        id: "observe".into(),
        pattern: "*/echo*".into(),
        method: "*".into(),
        stages: vec!["request".into(), "response".into()],
        script: None,
        breakpoint: Some(false),
        enabled: Some(true),
        order: None,
        folder_id: None,
        extra: Default::default(),
    }
}

async fn capture_echo(
    state: &SharedProxyState,
    proxy_addr: SocketAddr,
    port: u16,
) -> CaptureRecord {
    state.lock().discard_captures().unwrap();
    let payload = binary_payload(256 * 1024);
    let url = format!("http://127.0.0.1:{port}/echo");
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let reply = client
        .send(
            Method::POST,
            &url,
            &[("content-type", "application/octet-stream")],
            payload.clone(),
        )
        .await;
    assert_eq!(reply.status, 200);
    let records = wait_for_complete(state, 1).await;
    records.into_iter().next().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skipping_no_op_stages_captures_the_same_record_as_running_them() {
    // The origin answers with a gzip body, so the preview and size paths decode it.
    let text = "{\"synthetic\":\"response\",\"values\":[1,2,3]}".repeat(2200);
    let gz = gzip(text.as_bytes());
    let gz_len = gz.len();
    let origin = spawn_origin(move |req| {
        let gz = gz.clone();
        async move {
            let _ = req.into_body().collect().await;
            Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .header("content-encoding", "gzip")
                .body(boxed(gz))
                .unwrap()
        }
    })
    .await;
    let dir = TempDir::new("noop-skip");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");

    // No rules: the request and response stages are skipped.
    let skipped = capture_echo(&state, proxy_addr, origin.port()).await;

    // A matching rule without a script or breakpoint forces the full stages: message build, JSON
    // round trip, compare and the blocking hop. The capture must not differ.
    {
        let mut st = state.lock();
        st.rules = vec![pass_through_rule()];
        st.changed(None);
    }
    let full = capture_echo(&state, proxy_addr, origin.port()).await;

    assert_eq!(skipped.request, full.request);
    // The origin's `date` header ticks per second, so the two captures may differ in it alone.
    let without_date = |rec: &CaptureRecord| {
        let mut response = rec.response.clone().unwrap();
        response
            .headers
            .retain(|(k, _)| !k.eq_ignore_ascii_case("date"));
        response
    };
    assert_eq!(without_date(&skipped), without_date(&full));
    assert_eq!(skipped.status_code, full.status_code);
    assert_eq!(skipped.request_size, full.request_size);
    assert_eq!(skipped.request_size_encoded, full.request_size_encoded);
    assert_eq!(skipped.response_size, full.response_size);
    assert_eq!(skipped.response_size_encoded, full.response_size_encoded);
    assert_eq!(skipped.applied_rules, full.applied_rules);
    assert_eq!(skipped.logs, full.logs);

    // And both match what the pre-change code built from the same bytes.
    let payload = binary_payload(256 * 1024);
    let request = skipped.request.as_ref().unwrap();
    let b64 = base64::engine::general_purpose::STANDARD;
    assert_eq!(request.body_base64, b64.encode(&payload));
    assert_eq!(request.body, String::from_utf8_lossy(&payload));
    assert_eq!(request.size, Some(payload.len() as u64));
    assert_eq!(skipped.request_size, Some(payload.len() as u64));

    let expected_request = RuleRequest {
        url: skipped.url.clone(),
        method: "POST".into(),
        headers: request.headers.clone(),
        body: payload.clone(),
        is_streamed: false,
        body_unavailable: false,
    }
    .to_http_message();
    assert_eq!(*request, expected_request);

    let response = skipped.response.as_ref().unwrap();
    assert_eq!(response.body, text);
    assert_eq!(response.body_base64, b64.encode(gzip(text.as_bytes())));
    assert_eq!(response.size, Some(text.len() as u64));
    assert_eq!(response.encoded_size, Some(gz_len as u64));
    let expected_response = RuleResponse {
        status_code: 200,
        headers: response.headers.clone(),
        body: Some(gzip(text.as_bytes())),
        is_streamed: false,
    }
    .to_http_message();
    assert_eq!(*response, expected_response);

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// Rules that edit the request and response still work
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rules_that_edit_the_request_and_response_still_apply() {
    let origin = spawn_origin(|req| async move {
        let marker = req
            .headers()
            .get("x-edited")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("none")
            .to_string();
        let body = req.into_body().collect().await.unwrap().to_bytes();
        Response::builder()
            .status(200)
            .header("content-type", "text/plain")
            .body(boxed(format!(
                "saw:{marker}:{}",
                String::from_utf8_lossy(&body)
            )))
            .unwrap()
    })
    .await;
    let dir = TempDir::new("edit");
    let (proxy, state) = make_proxy(&dir);
    {
        let mut st = state.lock();
        st.rules = vec![Rule {
            id: "editor".into(),
            pattern: "*/edit*".into(),
            method: "*".into(),
            stages: vec!["request".into(), "response".into()],
            script: Some(
                r#"
function onRequest(ctx, url, req) {
  return { ...req, headers: [...req.headers, ["x-edited", "1"]], body: req.body + "|req" };
}
function onResponse(ctx, url, req, res) {
  return { ...res, body: res.body + "|res" };
}
"#
                .into(),
            ),
            breakpoint: Some(false),
            enabled: Some(true),
            order: None,
            folder_id: None,
            extra: Default::default(),
        }];
        st.changed(None);
    }
    let proxy_addr = proxy.start().await.expect("start proxy");
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let url = format!("http://127.0.0.1:{}/edit", origin.port());

    let reply = client
        .send(Method::POST, &url, &[], Bytes::from_static(b"hello"))
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(&reply.body[..], b"saw:1:hello|req|res");

    let records = wait_for_complete(&state, 1).await;
    let rec = &records[0];
    let request = rec.request.as_ref().unwrap();
    assert!(
        request
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-edited") && v == "1"),
        "captured request must show the edit: {:?}",
        request.headers
    );
    assert_eq!(request.body, "hello|req");
    assert_eq!(rec.response.as_ref().unwrap().body, "saw:1:hello|req|res");
    assert!(
        rec.applied_rules.is_none() || rec.applied_rules.as_ref().is_some_and(|r| r.is_empty()),
        "script rules do not add applied-rule entries"
    );

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// Large POST round trip
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_256_kib_post_round_trips_and_is_captured_intact() {
    let received: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let received_origin = Arc::clone(&received);
    let origin = spawn_origin(move |req| {
        let received = Arc::clone(&received_origin);
        async move {
            let body = req.into_body().collect().await.unwrap().to_bytes();
            *received.lock() = body.to_vec();
            Response::builder()
                .status(200)
                .header("content-type", "application/octet-stream")
                .body(boxed(body))
                .unwrap()
        }
    })
    .await;
    let dir = TempDir::new("large-post");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let url = format!("http://127.0.0.1:{}/upload", origin.port());

    let payload = binary_payload(256 * 1024);
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let reply = client
        .send(
            Method::POST,
            &url,
            &[("content-type", "application/octet-stream")],
            payload.clone(),
        )
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(
        &reply.body[..],
        &payload[..],
        "response bytes are forwarded intact"
    );
    assert_eq!(
        *received.lock(),
        payload,
        "origin receives the upload intact"
    );

    let records = wait_for_complete(&state, 1).await;
    let rec = &records[0];
    assert_eq!(rec.method, "POST");
    assert_eq!(rec.status_code, Some(200));
    let b64 = base64::engine::general_purpose::STANDARD;
    let request = rec.request.as_ref().unwrap();
    let response = rec.response.as_ref().unwrap();
    assert_eq!(b64.decode(&request.body_base64).unwrap(), payload);
    assert_eq!(b64.decode(&response.body_base64).unwrap(), payload);
    assert_eq!(request.size, Some(payload.len() as u64));
    assert_eq!(response.size, Some(payload.len() as u64));
    assert_eq!(rec.request_size, Some(payload.len() as u64));
    assert_eq!(rec.response_size, Some(payload.len() as u64));
    assert_eq!(request.body_unavailable, None);
    assert_eq!(response.body_unavailable, None);

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// Large request bodies are captured off the request path with identical results
// ---------------------------------------------------------------------------

async fn post_and_capture(
    state: &SharedProxyState,
    proxy_addr: SocketAddr,
    port: u16,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> CaptureRecord {
    state.lock().discard_captures().unwrap();
    let url = format!("http://127.0.0.1:{port}/upload");
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let reply = client.send(Method::POST, &url, headers, body).await;
    assert_eq!(reply.status, 200);
    wait_for_complete(state, 1)
        .await
        .into_iter()
        .next()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_request_bodies_are_stored_exactly_as_the_eager_capture_stored_them() {
    let received: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let origin = {
        let received = Arc::clone(&received);
        spawn_origin(move |req| {
            let received = Arc::clone(&received);
            async move {
                *received.lock() = req.into_body().collect().await.unwrap().to_bytes().to_vec();
                Response::builder().status(200).body(boxed("ok")).unwrap()
            }
        })
        .await
    };
    let dir = TempDir::new("deferred-shapes");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");

    let text = "{\"synthetic\":\"quote \\\" tab \\t\",\"n\":[1,2,3]}".repeat(1800);
    let gz_source = binary_payload(120 * 1024);
    let cases: Vec<(&str, Vec<(&str, &str)>, Vec<u8>)> = vec![
        (
            "binary",
            vec![("content-type", "application/octet-stream")],
            binary_payload(256 * 1024),
        ),
        (
            "text",
            vec![("content-type", "application/json")],
            text.into_bytes(),
        ),
        (
            "gzip",
            vec![
                ("content-type", "application/octet-stream"),
                ("content-encoding", "gzip"),
            ],
            gzip(&gz_source),
        ),
        (
            "invalid-gzip",
            vec![("content-type", "text/plain"), ("content-encoding", "gzip")],
            binary_payload(40 * 1024),
        ),
        (
            "small",
            vec![("content-type", "text/plain")],
            b"tiny".to_vec(),
        ),
        ("empty", vec![("content-type", "text/plain")], Vec::new()),
    ];

    for (label, headers, body) in cases {
        let rec = post_and_capture(&state, proxy_addr, origin.port(), &headers, body.clone()).await;
        assert_eq!(
            *received.lock(),
            body,
            "{label}: origin receives the upload intact"
        );

        // What the pre-change code stored: the message built eagerly from the same request.
        let request = rec.request.as_ref().unwrap();
        let expected = RuleRequest {
            url: rec.url.clone(),
            method: "POST".into(),
            headers: request.headers.clone(),
            body: body.clone(),
            is_streamed: false,
            body_unavailable: false,
        }
        .to_http_message();
        assert_eq!(*request, expected, "{label}: request message");
        assert_eq!(rec.request_size, expected.size, "{label}: request size");
        assert_eq!(
            rec.request_size_encoded, expected.encoded_size,
            "{label}: encoded size"
        );
        assert!(rec.seq.is_some(), "{label}: numbered");

        // The row in SQLite is the record's plain serialization, with the same retention size.
        let (stored, size) = {
            let st = state.lock();
            st.storage.flush();
            let conn = st.storage.connection();
            let stored: String = conn
                .query_row("SELECT payload FROM records WHERE id=?1", [&rec.id], |r| {
                    r.get(0)
                })
                .unwrap();
            (stored, st.record_sizes[&rec.id])
        };
        assert_eq!(
            stored,
            rec.storage_payload_json().unwrap(),
            "{label}: stored payload"
        );
        assert_eq!(size, stored.len(), "{label}: retention size");
    }

    proxy.stop(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pending_record_of_a_large_upload_appears_while_the_origin_is_still_working() {
    let release = Arc::new(tokio::sync::Notify::new());
    let origin = {
        let release = Arc::clone(&release);
        spawn_origin(move |req| {
            let release = Arc::clone(&release);
            async move {
                let _ = req.into_body().collect().await;
                release.notified().await;
                Response::builder().status(200).body(boxed("ok")).unwrap()
            }
        })
        .await
    };
    let dir = TempDir::new("deferred-pending");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let payload = binary_payload(256 * 1024);
    let url = format!("http://127.0.0.1:{}/upload", origin.port());

    let request = {
        let payload = payload.clone();
        tokio::spawn(async move {
            let mut client = KeepAliveClient::connect(proxy_addr).await;
            client
                .send(
                    Method::POST,
                    &url,
                    &[("content-type", "application/octet-stream")],
                    payload,
                )
                .await
                .status
        })
    };

    // The record shows up as pending, with the whole request already captured.
    assert!(
        wait_until(Duration::from_secs(5), || {
            state
                .lock()
                .records
                .values()
                .any(|r| r.state == "pending" && r.request.is_some())
        })
        .await,
        "the pending record must be visible while the upstream request is in flight"
    );
    let pending = state.lock().records.values().next().cloned().unwrap();
    let b64 = base64::engine::general_purpose::STANDARD;
    let message = pending.request.as_ref().unwrap();
    assert_eq!(message.body_base64, b64.encode(&payload));
    assert_eq!(message.body, String::from_utf8_lossy(&payload));
    assert_eq!(pending.status_code, None);

    // Completing it keeps the one record, numbered once, with the same request.
    release.notify_one();
    assert_eq!(request.await.unwrap(), 200);
    let records = wait_for_complete(&state, 1).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, pending.id);
    assert_eq!(records[0].seq, pending.seq);
    assert_eq!(records[0].request, pending.request);
    assert_eq!(records[0].response.as_ref().unwrap().body, "ok");

    proxy.stop(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fast_origin_never_completes_before_the_pending_save() {
    // Many large uploads answered immediately: each completion must find its pending record.
    let origin = spawn_origin(|req| async move {
        let _ = req.into_body().collect().await;
        Response::builder().status(200).body(boxed("ok")).unwrap()
    })
    .await;
    let dir = TempDir::new("deferred-fast");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let url = format!("http://127.0.0.1:{}/upload", origin.port());
    let payload = binary_payload(64 * 1024);

    let mut tasks = Vec::new();
    for _ in 0..24 {
        let url = url.clone();
        let payload = payload.clone();
        tasks.push(tokio::spawn(async move {
            let mut client = KeepAliveClient::connect(proxy_addr).await;
            client.send(Method::POST, &url, &[], payload).await.status
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap(), 200);
    }
    let records = wait_for_complete(&state, 24).await;
    assert_eq!(records.len(), 24);
    let mut seqs: Vec<u64> = records.iter().map(|r| r.seq.unwrap()).collect();
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), 24, "every capture is numbered exactly once");
    for rec in &records {
        assert_eq!(rec.status_code, Some(200));
        assert_eq!(
            rec.request.as_ref().unwrap().size,
            Some(payload.len() as u64)
        );
    }

    proxy.stop(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_uploads_while_paused_pass_through_uncaptured() {
    let received = Arc::new(Mutex::new(0usize));
    let origin = {
        let received = Arc::clone(&received);
        spawn_origin(move |req| {
            let received = Arc::clone(&received);
            async move {
                *received.lock() = req.into_body().collect().await.unwrap().to_bytes().len();
                Response::builder().status(200).body(boxed("ok")).unwrap()
            }
        })
        .await
    };
    let dir = TempDir::new("deferred-paused");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let url = format!("http://127.0.0.1:{}/upload", origin.port());
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let reply = client
        .send(Method::POST, &url, &[], binary_payload(256 * 1024))
        .await;
    assert_eq!((reply.status, &reply.body[..]), (200, &b"ok"[..]));
    assert_eq!(
        *received.lock(),
        256 * 1024,
        "paused traffic is forwarded unchanged"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        state.lock().records.is_empty(),
        "paused traffic is not captured"
    );

    proxy.stop(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_over_the_capture_cap_are_forwarded_whole_and_recorded_without_a_body() {
    let received = Arc::new(Mutex::new(0usize));
    let origin = {
        let received = Arc::clone(&received);
        spawn_origin(move |req| {
            let received = Arc::clone(&received);
            async move {
                *received.lock() = req.into_body().collect().await.unwrap().to_bytes().len();
                Response::builder().status(200).body(boxed("ok")).unwrap()
            }
        })
        .await
    };
    let dir = TempDir::new("deferred-over-cap");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let size = 9 * 1024 * 1024;
    let rec = post_and_capture(
        &state,
        proxy_addr,
        origin.port(),
        &[("content-type", "application/octet-stream")],
        binary_payload(size),
    )
    .await;
    assert_eq!(*received.lock(), size, "the whole upload is forwarded");
    let request = rec.request.as_ref().unwrap();
    assert_eq!(request.body_unavailable, None);
    assert_eq!(request.body_stored, Some(true));
    assert!(request.body_file.is_some());
    assert!(request.body_base64.is_empty());
    let loaded = state
        .lock()
        .load_full_body(&rec.id, streamglass_core::BodySide::Request)
        .expect("load spilled upload");
    assert_eq!(loaded.len(), size);

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// A clear or delete that lands before the deferred first save removes the capture
// ---------------------------------------------------------------------------

/// Send a large upload while the test holds the engine lock, so the deferred first save of its
/// pending record cannot land. `remove` runs under that lock once the capture is announced but
/// unsaved, which is where a clear or delete would find the record had it been saved up front.
/// Returns the origin's received length and the captures left afterwards.
async fn upload_with_removal_before_first_save(
    remove: impl FnOnce(&mut EngineState, &str) + Send + 'static,
) -> (usize, usize, usize) {
    let received = Arc::new(Mutex::new(0usize));
    let origin = {
        let received = Arc::clone(&received);
        spawn_origin(move |req| {
            let received = Arc::clone(&received);
            async move {
                *received.lock() = req.into_body().collect().await.unwrap().to_bytes().len();
                Response::builder().status(200).body(boxed("ok")).unwrap()
            }
        })
        .await
    };
    let dir = TempDir::new("removal-before-save");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let published = state.lock().published();
    let url = format!("http://127.0.0.1:{}/upload", origin.port());

    // A first request establishes the kept-alive connection (accepting takes the engine lock).
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    assert_eq!(client.get(&url).await.status, 200);
    wait_for_complete(&state, 1).await;
    state.lock().discard_captures().unwrap();

    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (ids_tx, ids_rx) = std::sync::mpsc::channel::<String>();
    let held = Arc::clone(&state);
    let holder = std::thread::spawn(move || {
        let mut engine = held.lock();
        locked_tx.send(()).unwrap();
        let id = ids_rx.recv().unwrap();
        remove(&mut engine, &id);
    });
    locked_rx.recv().unwrap();

    let upload = tokio::spawn(async move {
        client
            .send(Method::POST, &url, &[], binary_payload(256 * 1024))
            .await
            .status
    });
    // Poll without the async timer: the proxy's flow is parked on the held engine lock.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while published.unsaved_ids().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        !published.unsaved_ids().is_empty(),
        "the deferred save must be announced while the engine lock is held"
    );
    let id = published.unsaved_ids().remove(0);
    ids_tx.send(id).unwrap();
    holder.join().unwrap();

    assert_eq!(
        upload.await.unwrap(),
        200,
        "the client still gets its response"
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (in_memory, stored) = {
        let st = state.lock();
        st.storage.flush();
        let conn = st.storage.connection();
        let stored: i64 = conn
            .query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))
            .unwrap();
        (st.records.len(), stored as usize)
    };
    assert!(published.unsaved_ids().is_empty(), "the save settled");
    let received = *received.lock();
    proxy.stop(None).await;
    (received, in_memory, stored)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_before_the_deferred_save_leaves_nothing_behind() {
    let (received, in_memory, stored) = upload_with_removal_before_first_save(|engine, _| {
        engine.discard_captures().unwrap();
    })
    .await;
    assert_eq!(received, 256 * 1024, "the upload is still forwarded whole");
    assert_eq!(
        (in_memory, stored),
        (0, 0),
        "the cleared capture is not recreated"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_by_id_before_the_deferred_save_leaves_nothing_behind() {
    let (received, in_memory, stored) = upload_with_removal_before_first_save(|engine, id| {
        assert_eq!(
            engine.delete_records(Some(id), None).unwrap(),
            0,
            "nothing saved yet"
        );
    })
    .await;
    assert_eq!(received, 256 * 1024);
    assert_eq!(
        (in_memory, stored),
        (0, 0),
        "the deleted capture is not recreated"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_another_record_before_the_deferred_save_keeps_the_capture() {
    let (received, in_memory, stored) = upload_with_removal_before_first_save(|engine, _| {
        engine.delete_records(Some("some-other-id"), None).unwrap();
        engine.delete_records(None, Some("192.0.2.77")).unwrap();
    })
    .await;
    assert_eq!(received, 256 * 1024);
    assert_eq!(
        (in_memory, stored),
        (1, 1),
        "unrelated deletes do not suppress the save"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clearing_between_the_pending_save_and_completion_leaves_nothing_behind() {
    let release = Arc::new(tokio::sync::Notify::new());
    let origin = {
        let release = Arc::clone(&release);
        spawn_origin(move |req| {
            let release = Arc::clone(&release);
            async move {
                let _ = req.into_body().collect().await;
                release.notified().await;
                Response::builder().status(200).body(boxed("ok")).unwrap()
            }
        })
        .await
    };
    let dir = TempDir::new("clear-mid-flow");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let url = format!("http://127.0.0.1:{}/upload", origin.port());
    let upload = tokio::spawn(async move {
        let mut client = KeepAliveClient::connect(proxy_addr).await;
        client
            .send(Method::POST, &url, &[], binary_payload(256 * 1024))
            .await
            .status
    });
    assert!(
        wait_until(Duration::from_secs(5), || {
            state.lock().records.values().any(|r| r.state == "pending")
        })
        .await
    );
    state.lock().discard_captures().unwrap();
    release.notify_one();
    assert_eq!(upload.await.unwrap(), 200);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (in_memory, stored) = {
        let st = state.lock();
        st.storage.flush();
        let stored: i64 = st
            .storage
            .connection()
            .query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))
            .unwrap();
        (st.records.len(), stored)
    };
    assert_eq!(
        (in_memory, stored),
        (0, 0),
        "completion never recreates a cleared capture"
    );
    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// Streaming-tee upload, merged deferred completion, large responses, and SWAR
// ---------------------------------------------------------------------------

fn sha256_hex(bytes: &[u8]) -> String {
    body_summary(Some(bytes))["sha256"]
        .as_str()
        .expect("sha256 digest")
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streaming_tee_256k_post_captures_exact_bytes_sha256_and_response() {
    let response_payload = binary_payload(32 * 1024);
    let response_for_origin = response_payload.clone();
    let received: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    let received_origin = Arc::clone(&received);
    let origin = spawn_origin(move |req| {
        let received = Arc::clone(&received_origin);
        let resp_body = response_for_origin.clone();
        async move {
            let body = req.into_body().collect().await.unwrap().to_bytes();
            *received.lock() = body.to_vec();
            Response::builder()
                .status(200)
                .header("content-type", "application/octet-stream")
                .body(boxed(resp_body))
                .unwrap()
        }
    })
    .await;

    let dir = TempDir::new("tee-256k");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let url = format!("http://127.0.0.1:{}/tee-upload", origin.port());

    let payload = binary_payload(256 * 1024);
    let expected_req_sha = sha256_hex(&payload);
    let expected_resp_sha = sha256_hex(&response_payload);

    // Send 256 KiB across 16 distinct 16 KiB frames with an explicit Content-Length so
    // `TeeUploadBody::poll_frame` processes multiple frames before EOF.
    let frames: Vec<Result<hyper::body::Frame<Bytes>, std::io::Error>> = payload
        .chunks(16 * 1024)
        .map(|chunk| Ok(hyper::body::Frame::data(Bytes::copy_from_slice(chunk))))
        .collect();
    let streamed_body: BoxedBody =
        http_body_util::StreamBody::new(futures_util::stream::iter(frames)).boxed();

    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let req = Request::builder()
        .method(Method::POST)
        .uri(&url)
        .header("content-type", "application/octet-stream")
        .header("content-length", payload.len().to_string())
        .body(streamed_body)
        .unwrap();
    let resp = client.sender.send_request(req).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let reply_body = resp.into_body().collect().await.unwrap().to_bytes();

    let origin_bytes = received.lock().clone();
    assert_eq!(origin_bytes.len(), payload.len());
    assert_eq!(sha256_hex(&origin_bytes), expected_req_sha);
    assert_eq!(origin_bytes, payload);

    assert_eq!(reply_body.len(), response_payload.len());
    assert_eq!(sha256_hex(&reply_body), expected_resp_sha);
    assert_eq!(&reply_body[..], &response_payload[..]);

    let records = wait_for_complete(&state, 1).await;
    let rec = &records[0];
    assert_eq!(rec.state, "complete");
    assert_eq!(rec.status_code, Some(200));

    let b64 = base64::engine::general_purpose::STANDARD;
    let captured_req = rec.request.as_ref().unwrap();
    let captured_req_bytes = b64.decode(&captured_req.body_base64).unwrap();
    assert_eq!(sha256_hex(&captured_req_bytes), expected_req_sha);
    assert_eq!(captured_req_bytes, payload);
    assert_eq!(captured_req.size, Some(payload.len() as u64));
    assert_eq!(rec.request_size, Some(payload.len() as u64));
    assert_eq!(captured_req.body_unavailable, None);

    let captured_resp = rec.response.as_ref().unwrap();
    let captured_resp_bytes = b64.decode(&captured_resp.body_base64).unwrap();
    assert_eq!(sha256_hex(&captured_resp_bytes), expected_resp_sha);
    assert_eq!(captured_resp_bytes, response_payload);
    assert_eq!(captured_resp.size, Some(response_payload.len() as u64));
    assert_eq!(rec.response_size, Some(response_payload.len() as u64));
    assert_eq!(captured_resp.body_unavailable, None);

    proxy.stop(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_origin_merges_deferred_save_and_slow_origin_orders_pending_then_complete() {
    let slow_release = Arc::new(tokio::sync::Notify::new());
    let origin = {
        let slow_release = Arc::clone(&slow_release);
        spawn_origin(move |req| {
            let slow_release = Arc::clone(&slow_release);
            let is_slow = req.uri().path().contains("slow");
            async move {
                let _ = req.into_body().collect().await;
                if is_slow {
                    slow_release.notified().await;
                }
                Response::builder()
                    .status(200)
                    .body(boxed(if is_slow { "slow-ok" } else { "fast-ok" }))
                    .unwrap()
            }
        })
        .await
    };

    let dir = TempDir::new("fast-and-slow-deferred");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let mut events_rx = proxy.subscribe();

    let payload = binary_payload(256 * 1024);
    let fast_url = format!("http://127.0.0.1:{}/fast", origin.port());
    let slow_url = format!("http://127.0.0.1:{}/slow", origin.port());
    let mut client = KeepAliveClient::connect(proxy_addr).await;

    // 1) Fast origin: 512 KiB binary uploads answered immediately should fold request capture and
    // response completion into a single `complete` save on the blocking worker.
    let fast_payload = binary_payload(512 * 1024);
    let mut fast_ids = Vec::new();
    for _ in 0..5 {
        let reply = client
            .send(
                Method::POST,
                &fast_url,
                &[("content-type", "application/octet-stream")],
                fast_payload.clone(),
            )
            .await;
        assert_eq!((reply.status, &reply.body[..]), (200, &b"fast-ok"[..]));
    }

    let records = wait_for_complete(&state, 5).await;
    assert_eq!(records.len(), 5);
    for rec in &records {
        fast_ids.push(rec.id.clone());
        assert_eq!(rec.response.as_ref().unwrap().body, "fast-ok");
        assert_eq!(rec.request_size, Some(fast_payload.len() as u64));
    }

    let mut events_by_id: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    while let Ok(ev) = events_rx.try_recv() {
        if let ProxyEvent::RecordUpdated { id, state } = ev {
            events_by_id.entry(id).or_default().push(state);
        }
    }
    let mut folded_count = 0usize;
    for id in &fast_ids {
        let states = events_by_id.get(id).expect("fast record updated");
        assert!(
            states.as_slice() == ["complete"] || states.as_slice() == ["pending", "complete"],
            "unexpected state transitions for fast upload {id}: {states:?}"
        );
        if states.as_slice() == ["complete"] {
            folded_count += 1;
        }
    }
    assert!(
        folded_count >= 1,
        "expected fast-origin uploads to fold into a single complete save (events: {events_by_id:?})"
    );

    // 2) Slow origin: pending save lands while origin is still working, then completion updates
    // the same record in place.
    let slow_payload = payload.clone();
    let slow_task = tokio::spawn(async move {
        let mut slow_client = KeepAliveClient::connect(proxy_addr).await;
        slow_client
            .send(
                Method::POST,
                &slow_url,
                &[("content-type", "application/octet-stream")],
                slow_payload,
            )
            .await
    });

    assert!(
        wait_until(Duration::from_secs(5), || {
            state
                .lock()
                .records
                .values()
                .any(|r| !fast_ids.contains(&r.id) && r.state == "pending" && r.request.is_some())
        })
        .await,
        "slow-origin upload must publish a pending record before response headers arrive"
    );
    let slow_pending = state
        .lock()
        .records
        .values()
        .find(|r| !fast_ids.contains(&r.id))
        .cloned()
        .unwrap();

    slow_release.notify_one();
    let slow_reply = slow_task.await.unwrap();
    assert_eq!(
        (slow_reply.status, &slow_reply.body[..]),
        (200, &b"slow-ok"[..])
    );

    let all_records = wait_for_complete(&state, 6).await;
    let slow_done = all_records
        .iter()
        .find(|r| r.id == slow_pending.id)
        .expect("slow record completed");
    assert_eq!(slow_done.seq, slow_pending.seq);
    assert_eq!(slow_done.request, slow_pending.request);
    assert_eq!(slow_done.response.as_ref().unwrap().body, "slow-ok");

    let mut slow_states = Vec::new();
    while let Ok(ev) = events_rx.try_recv() {
        if let ProxyEvent::RecordUpdated { id, state } = ev
            && id == slow_pending.id
        {
            slow_states.push(state);
        }
    }
    assert_eq!(
        slow_states,
        vec!["pending".to_string(), "complete".to_string()],
        "slow origin must emit pending followed by complete"
    );

    proxy.stop(None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clear_captures_during_deferred_upload_and_large_response_never_resurrects() {
    let release = Arc::new(tokio::sync::Notify::new());
    let large_resp = binary_payload(48 * 1024);
    let origin = {
        let release = Arc::clone(&release);
        let large_resp = large_resp.clone();
        spawn_origin(move |req| {
            let release = Arc::clone(&release);
            let large_resp = large_resp.clone();
            let wait_gate = req.uri().path().contains("wait");
            async move {
                let _ = req.into_body().collect().await;
                if wait_gate {
                    release.notified().await;
                }
                Response::builder()
                    .status(200)
                    .header("content-type", "application/octet-stream")
                    .body(boxed(large_resp))
                    .unwrap()
            }
        })
        .await
    };

    let dir = TempDir::new("clear-deferred-completion");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let published = state.lock().published();

    // Establish a kept-alive connection with a warm-up request so accept-time engine locking
    // completes before `holder` acquires `state.lock()`.
    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let fast_url = format!("http://127.0.0.1:{}/fast", origin.port());
    let wait_url = format!("http://127.0.0.1:{}/wait", origin.port());
    assert_eq!(client.get(&fast_url).await.status, 200);
    wait_for_complete(&state, 1).await;
    state.lock().discard_captures().unwrap();

    // Case A: Clear while a 256 KiB tee upload + 48 KiB deferred completion is waiting on state.
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (clear_tx, clear_rx) = std::sync::mpsc::channel::<()>();
    let held = Arc::clone(&state);
    let holder = std::thread::spawn(move || {
        let mut engine = held.lock();
        locked_tx.send(()).unwrap();
        clear_rx.recv().unwrap();
        engine.discard_captures().unwrap();
    });
    locked_rx.recv().unwrap();

    let reply = client
        .send(
            Method::POST,
            &fast_url,
            &[("content-type", "application/octet-stream")],
            binary_payload(256 * 1024),
        )
        .await;
    assert_eq!(reply.status, 200);
    assert_eq!(&reply.body[..], &large_resp[..]);
    assert!(
        !published.unsaved_ids().is_empty(),
        "unsaved capture must be tracked until settled under the engine lock"
    );
    clear_tx.send(()).unwrap();
    holder.join().unwrap();

    assert!(
        wait_until(Duration::from_secs(5), || published
            .unsaved_ids()
            .is_empty())
        .await,
        "deferred save must settle after engine lock is released"
    );
    {
        let st = state.lock();
        st.storage.flush();
        let stored: i64 = st
            .storage
            .connection()
            .query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))
            .unwrap();
        assert_eq!((st.records.len(), stored), (0, 0));
    }

    // Case B: Small GET with a 48 KiB deferred response cleared while waiting on the origin.
    let wait_req = tokio::spawn(async move { client.get(&wait_url).await });
    assert!(
        wait_until(Duration::from_secs(5), || {
            state.lock().records.values().any(|r| r.state == "pending")
        })
        .await
    );
    state.lock().discard_captures().unwrap();
    release.notify_one();

    let wait_reply = wait_req.await.unwrap();
    assert_eq!(wait_reply.status, 200);
    assert_eq!(&wait_reply.body[..], &large_resp[..]);

    proxy.stop(None).await;
    let st = state.lock();
    st.storage.flush();
    let stored: i64 = st
        .storage
        .connection()
        .query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        (st.records.len(), stored),
        (0, 0),
        "standalone deferred completion must never resurrect a cleared record"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_response_deferred_completion_flushes_cleanly_on_proxy_stop() {
    let payload = binary_payload(87 * 1024);
    let expected_sha = sha256_hex(&payload);
    let origin_payload = payload.clone();
    let origin = spawn_origin(move |_req| {
        let body = origin_payload.clone();
        async move {
            Response::builder()
                .status(200)
                .header("content-type", "application/octet-stream")
                .body(boxed(body))
                .unwrap()
        }
    })
    .await;

    let dir = TempDir::new("large-resp-stop-flush");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let url = format!("http://127.0.0.1:{}/cdn-asset", origin.port());

    let mut client = KeepAliveClient::connect(proxy_addr).await;
    let reply = client.get(&url).await;
    assert_eq!(reply.status, 200);
    assert_eq!(&reply.body[..], &payload[..]);

    // Immediately stop the proxy without polling `wait_for_complete`: `stop()` must drain
    // deferred completions before returning.
    proxy.stop(None).await;

    let st = state.lock();
    assert_eq!(st.records.len(), 1);
    let rec = st.records.values().next().unwrap();
    assert_eq!(rec.state, "complete");
    assert_eq!(rec.status_code, Some(200));
    assert_eq!(rec.response_size, Some(payload.len() as u64));

    let b64 = base64::engine::general_purpose::STANDARD;
    let resp = rec.response.as_ref().unwrap();
    let decoded = b64.decode(&resp.body_base64).unwrap();
    assert_eq!(sha256_hex(&decoded), expected_sha);
    assert_eq!(decoded, payload);

    st.storage.flush();
    let stored: String = st
        .storage
        .connection()
        .query_row("SELECT payload FROM records WHERE id=?1", [&rec.id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(stored, rec.storage_payload_json().unwrap());
}

#[test]
fn json_escaped_len_matches_serde_json_across_edge_cases() {
    use streamglass_core::models::json_escaped_len;

    let check = |s: &str, label: &str| {
        let expected = serde_json::to_string(s).unwrap().len() - 2;
        assert_eq!(json_escaped_len(s), expected, "mismatch for {label}");
    };

    check("", "empty");
    for len in 0..=33 {
        let ascii = "a".repeat(len);
        check(&ascii, &format!("plain ascii len={len}"));
    }

    // Every control byte (0x00..=0x1f), quote, backslash, and neighbors at every lane 0..8.
    let interesting: Vec<char> = (0u8..=0x23)
        .chain([b'[', b'\\', b']', 0x7e, 0x7f])
        .map(char::from)
        .collect();
    for ch in interesting {
        let single = ch.to_string();
        check(&single, &format!("single U+{:04X}", ch as u32));
        for lane in 0..8 {
            let mut s = "x".repeat(lane);
            s.push(ch);
            s.push_str(&"y".repeat(16 - lane));
            check(&s, &format!("U+{:04X} at lane {lane}", ch as u32));
        }
    }

    // Adjacent pairs that could trigger cross-lane borrows in SWAR subtraction.
    for a in [0x00u8, 0x08, 0x0a, 0x1f, 0x20, 0x22, 0x5c, 0x7f] {
        for b in [0x00u8, 0x09, 0x1f, 0x20, 0x21, 0x22, 0x5c, 0x7f] {
            let mut s = String::from("012345");
            s.push(char::from(a));
            s.push(char::from(b));
            s.push_str("ABCDEFGH");
            check(&s, &format!("pair {a:#04x},{b:#04x}"));
        }
    }

    // Multibyte UTF-8 (2-, 3-, 4-byte scalars + replacement char U+FFFD) mixed with escapes.
    let utf8_mix =
        "café € 🚀 \u{FFFD}\u{FFFD}\u{FFFD} \"quote\" \\slash\\ \0\x01\x08\t\n\x0b\x0c\r\x1f end";
    check(utf8_mix, "utf8 mix");
    for pad in 0..8 {
        let padded = format!("{}{utf8_mix}", "z".repeat(pad));
        check(&padded, &format!("utf8 mix pad={pad}"));
    }

    // Pure base64 fast-skip (64 KiB, zero escapes) and lossy binary payload (64 KiB).
    let bin = binary_payload(64 * 1024);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bin);
    check(&b64, "64 KiB base64");
    let lossy = String::from_utf8_lossy(&bin);
    check(&lossy, "64 KiB lossy binary");
}
