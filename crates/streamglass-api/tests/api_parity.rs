//! Integration parity tests for `streamglass-api` against `backend/api.py` contracts.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::Method;
use base64::Engine as _;
use futures_util::StreamExt;
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use sha2::Sha256;
use streamglass_api::{ApiConfig, ApiState, build_router, serve_listener};
use streamglass_core::{
    ApplicationInfo, CaptureRecord, CodecProfile, EngineState, HttpMessage, MapLocalRule,
    NetworkConditioner, SseEvent, TrafficRulesConfig,
};
use streamglass_proxy::{ProxyConfig, ProxyRuntime};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("streamglass-api-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct TestServer {
    _dir: TempDir,
    addr: SocketAddr,
    host: String,
    token: String,
    approval_key: Vec<u8>,
    state: ApiState,
    client: Client<hyper_util::client::legacy::connect::HttpConnector, Full<bytes::Bytes>>,
}

impl TestServer {
    async fn start(allow_dev_origin: bool) -> Self {
        let dir = TempDir::new("srv");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();

        let engine = EngineState::open(&dir.path, port, None)
            .unwrap()
            .wrap_shared();
        let engine_proxy = Arc::new(parking_lot::Mutex::new({
            drop(engine);
            EngineState::open(&dir.path, port, None).unwrap()
        }));

        let approval_key = b"synthetic-approval-key-0123456789".to_vec();
        let mut pcfg = ProxyConfig::new(&dir.path);
        pcfg.mcp_approval_key = Some(approval_key.clone());
        let proxy = ProxyRuntime::with_config(engine_proxy, pcfg).unwrap();

        let token = "synthetic-management-token-24chars".to_string();
        let mut cfg = ApiConfig::new(port, token.clone());
        cfg.allow_dev_origin = allow_dev_origin;
        cfg.mcp_approval_key = Some(approval_key.clone());

        let state = ApiState::new(proxy, cfg);
        let router = build_router(state.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let client = Client::builder(TokioExecutor::new()).build_http();
        Self {
            _dir: dir,
            addr,
            host: format!("127.0.0.1:{port}"),
            token,
            approval_key,
            state,
            client,
        }
    }

    async fn req(
        &self,
        method: Method,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        body: Option<bytes::Bytes>,
    ) -> (u16, hyper::HeaderMap, bytes::Bytes) {
        let uri = format!("http://{}{}", self.addr, path_and_query);
        let mut builder = Request::builder().method(method).uri(uri);
        let has_host = extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("host"));
        if !has_host {
            builder = builder.header("Host", &self.host);
        }
        let has_auth = extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
        if !has_auth {
            builder = builder.header("Authorization", format!("Bearer {}", self.token));
        }
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        let req = builder.body(Full::new(body.unwrap_or_default())).unwrap();
        let resp = self.client.request(req).await.unwrap();
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, headers, bytes)
    }

    async fn json_req(
        &self,
        method: Method,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
        json_body: Option<Value>,
    ) -> (u16, hyper::HeaderMap, Value) {
        let mut hdrs = extra_headers.to_vec();
        let bytes = json_body.map(|v| {
            hdrs.push(("Content-Type", "application/json"));
            bytes::Bytes::from(serde_json::to_vec(&v).unwrap())
        });
        let (status, headers, raw) = self.req(method, path_and_query, &hdrs, bytes).await;
        let val = if raw.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&raw)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).to_string()))
        };
        (status, headers, val)
    }

    fn sign_stamp(&self, stamp: &str) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.approval_key).unwrap();
        mac.update(stamp.as_bytes());
        let bytes = mac.finalize().into_bytes();
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn make_record(id: &str, url: &str, started_at: f64, events: usize) -> CaptureRecord {
    let sse_events: Vec<SseEvent> = (0..events)
        .map(|n| SseEvent {
            event: Some("message".to_string()),
            data: Some(format!(r#"{{"n":{n}}}"#)),
            id: None,
            retry: None,
            raw: Some(format!("data: {{\"n\":{n}}}\n\n")),
            raw_base64: Some(
                base64::engine::general_purpose::STANDARD
                    .encode(format!("data: {{\"n\":{n}}}\n\n").as_bytes()),
            ),
            dispatch: Some(true),
            sequence: (n + 1) as u64,
            received_at: Some(started_at + n as f64 * 0.1),
            gap_ms: None,
            forwarded: Some(true),
            forwarded_at: None,
            processed_at: Some(started_at + n as f64 * 0.1),
            timing_deferred: None,
            extra: Default::default(),
        })
        .collect();

    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        url: url.to_string(),
        method: "GET".to_string(),
        status_code: Some(200),
        device: "127.0.0.1".to_string(),
        started_at,
        ended_at: Some(started_at + 0.5),
        duration_ms: Some(500.0),
        state: "complete".to_string(),
        event_count: events as u64,
        events: sse_events,
        request: Some(HttpMessage {
            url: Some(url.to_string()),
            method: Some("GET".to_string()),
            headers: vec![
                ("Host".to_string(), "api.example.test".to_string()),
                ("X-Request-Id".to_string(), format!("req-{id}")),
            ],
            body: r#"{"searchId":"search-99"}"#.to_string(),
            body_base64: base64::engine::general_purpose::STANDARD
                .encode(br#"{"searchId":"search-99"}"#),
            size: Some(24),
            encoded_size: Some(24),
            ..Default::default()
        }),
        response: Some(HttpMessage {
            status_code: Some(200),
            headers: vec![(
                "content-type".to_string(),
                if events > 0 {
                    "text/event-stream".to_string()
                } else {
                    "application/json".to_string()
                },
            )],
            body: if events > 0 {
                String::new()
            } else {
                r#"{"ok":true}"#.to_string()
            },
            body_base64: if events > 0 {
                String::new()
            } else {
                base64::engine::general_purpose::STANDARD.encode(br#"{"ok":true}"#)
            },
            size: Some(if events > 0 { 0 } else { 11 }),
            encoded_size: Some(if events > 0 { 0 } else { 11 }),
            ..Default::default()
        }),
        is_sse: if events > 0 { Some(true) } else { None },
        ..Default::default()
    }
}

#[tokio::test]
async fn security_host_origin_bearer_and_ws_query_rejection() {
    let srv = TestServer::start(false).await;

    // 1. Exact Host required (no CORS headers on host_denied)
    for bad_host in [
        "evil.test:47821",
        "127.0.0.1:47822",
        &format!("{}.evil.test", srv.host),
    ] {
        let (status, hdrs, body) = srv
            .json_req(
                Method::GET,
                "/api/state",
                &[("Host", bad_host), ("Origin", "app://streamglass")],
                None,
            )
            .await;
        assert_eq!(status, 403);
        assert_eq!(body["error"]["code"], "host_denied");
        assert!(hdrs.get("access-control-allow-origin").is_none());
    }
    let localhost_host = format!("localhost:{}", srv.addr.port());
    let (status, _, _) = srv
        .json_req(
            Method::GET,
            "/api/state",
            &[("Host", &localhost_host)],
            None,
        )
        .await;
    assert_eq!(status, 200);

    // 2. Origin check rejects unknown & :5173 when allow_dev_origin=false (no CORS headers)
    for bad_origin in ["null", "https://evil.test", "http://127.0.0.1:5173"] {
        let (status, hdrs, body) = srv
            .json_req(Method::GET, "/api/state", &[("Origin", bad_origin)], None)
            .await;
        assert_eq!(status, 403);
        assert_eq!(body["error"]["code"], "origin_denied");
        assert!(hdrs.get("access-control-allow-origin").is_none());
    }

    // 3. OPTIONS preflight returns 204 with CORS + Cache-Control without token
    let (status, hdrs, _) = srv
        .req(
            Method::OPTIONS,
            "/api/settings",
            &[("Origin", "app://streamglass"), ("Authorization", "")],
            None,
        )
        .await;
    assert_eq!(status, 204);
    assert_eq!(hdrs.get("cache-control").unwrap(), "no-store");
    assert_eq!(
        hdrs.get("access-control-allow-origin").unwrap(),
        "app://streamglass"
    );

    // 4. Bearer token check rejects empty, wrong, non-Bearer, non-ASCII, and ?token= query auth
    for bad_auth in ["", "Bearer wrong", &srv.token, "Bearer café"] {
        let (status, hdrs, body) = srv
            .json_req(
                Method::GET,
                "/api/state",
                &[("Authorization", bad_auth), ("Origin", "app://streamglass")],
                None,
            )
            .await;
        assert_eq!(status, 401);
        assert_eq!(body["error"]["code"], "unauthorized");
        assert_eq!(hdrs.get("cache-control").unwrap(), "no-store");
        assert_eq!(
            hdrs.get("access-control-allow-origin").unwrap(),
            "app://streamglass"
        );
    }

    // Query ?token= must NOT authorize REST or WS
    let (status, _, body) = srv
        .json_req(
            Method::GET,
            &format!("/api/state?token={}", srv.token),
            &[("Authorization", "")],
            None,
        )
        .await;
    assert_eq!(status, 401);
    assert_eq!(body["error"]["code"], "unauthorized");

    let ws_bad_url = format!("ws://{}/api/ws?token={}", srv.host, srv.token);
    let ws_bad_req = ws_bad_url.into_client_request().unwrap();
    let ws_stream = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
    let ws_err = tokio_tungstenite::client_async(ws_bad_req, ws_stream)
        .await
        .expect_err("WS query token must be rejected");
    match ws_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status().as_u16(), 401);
        }
        other => panic!("unexpected WS error: {other}"),
    }

    // 5. Dev origin allowed when allow_dev_origin=true
    let dev_srv = TestServer::start(true).await;
    let (status, hdrs, _) = dev_srv
        .json_req(
            Method::GET,
            "/api/state",
            &[("Origin", "http://127.0.0.1:5173")],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        hdrs.get("access-control-allow-origin").unwrap(),
        "http://127.0.0.1:5173"
    );
}

#[tokio::test]
async fn state_etag_304_since_delta_compact_records_and_websocket() {
    let srv = TestServer::start(false).await;
    let icon = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/a9sAAAAASUVORK5CYII=";

    let mut rec_a = make_record("a", "https://api.example.test/a", 100.0, 3);
    rec_a.application = Some(ApplicationInfo {
        id: Some("bundle:com.example.app".to_string()),
        name: Some("ExampleApp".to_string()),
        kind: Some("application".to_string()),
        icon: Some(icon.to_string()),
        ..Default::default()
    });
    let rec_b = make_record("b", "https://api.example.test/b", 200.0, 0);

    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(rec_a).unwrap();
        guard.save_record(rec_b).unwrap();
    }

    // Full snapshot
    let (status, hdrs, first) = srv.json_req(Method::GET, "/api/state", &[], None).await;
    assert_eq!(status, 200);
    let etag1 = first["etag"].as_str().unwrap().to_string();
    assert!(hdrs.get("etag").is_some());
    assert_eq!(first["records"][0]["id"], "b");
    assert_eq!(first["records"][1]["id"], "a");
    assert!(first["records"][1]["application"].get("icon").is_none());
    assert_eq!(first["applicationIcons"]["bundle:com.example.app"], icon);

    // ?etag= unchanged response (200 {"unchanged": true, "etag": ...})
    let (status, _, unchanged) = srv
        .json_req(Method::GET, &format!("/api/state?etag={etag1}"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(unchanged, json!({ "unchanged": true, "etag": etag1 }));

    // If-None-Match -> 304 Not Modified
    let (status, _, raw) = srv
        .req(
            Method::GET,
            "/api/state",
            &[("If-None-Match", &format!("\"{etag1}\""))],
            None,
        )
        .await;
    assert_eq!(status, 304);
    assert!(raw.is_empty());

    // Mutate only `a` -> ?since= returns delta with only `a`, full `ids`, and no applicationIcons
    let since = format!(
        "{}:{}",
        first["instance"].as_str().unwrap(),
        first["revision"]
    );
    let (status, _, _) = srv
        .json_req(
            Method::POST,
            "/api/records/a/pin",
            &[],
            Some(json!({ "pinned": true })),
        )
        .await;
    assert_eq!(status, 200);

    let (status, _, delta) = srv
        .json_req(
            Method::GET,
            &format!("/api/state?since={since}&etag={etag1}"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(delta["delta"], json!(true));
    assert_eq!(delta["ids"], json!(["b", "a"]));
    assert_eq!(delta["rows"].as_array().unwrap().len(), 1);
    assert_eq!(delta["rows"][0]["id"], "a");
    assert_eq!(delta["rows"][0]["pinned"], json!(true));
    assert!(delta.get("applicationIcons").is_none());

    // Compact + afterEvent
    let (status, _, compact) = srv
        .json_req(
            Method::GET,
            "/api/records/a?compact=1&afterEvent=2",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(compact["eventsFrom"], 2);
    assert_eq!(compact["events"].as_array().unwrap().len(), 1);
    assert_eq!(compact["events"][0]["sequence"], 3);
    assert!(compact["events"][0].get("raw").is_none());
    assert!(compact["events"][0].get("rawBase64").is_none());

    let (status, _, reset) = srv
        .json_req(
            Method::GET,
            "/api/records/a?compact=1&afterEvent=99",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(reset["eventsFrom"], 0);
    assert_eq!(reset["events"].as_array().unwrap().len(), 3);

    let (status, _, bad_after) = srv
        .json_req(Method::GET, "/api/records/a?afterEvent=nope", &[], None)
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad_after["error"]["code"], "invalid_request");

    // Events, body, analysis, note, annotation
    let (status, _, evs) = srv
        .json_req(
            Method::GET,
            "/api/records/a/events?compact=1&afterEvent=1",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(evs["eventsFrom"], 1);
    assert_eq!(evs["events"].as_array().unwrap().len(), 2);

    let (status, _, raw_body) = srv.req(Method::GET, "/api/records/b/body", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(raw_body.as_ref(), br#"{"ok":true}"#);

    let (status, _, analysis) = srv
        .json_req(Method::GET, "/api/records/b/analysis", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(analysis["id"], "b");
    assert!(
        analysis["correlations"]
            .as_array()
            .unwrap()
            .contains(&json!("search-99"))
    );

    let (status, _, note_res) = srv
        .json_req(
            Method::PUT,
            "/api/records/b/note",
            &[],
            Some(json!({ "note": "checked", "color": "blue" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(note_res["note"], "checked");
    assert_eq!(note_res["color"], "blue");

    // WebSocket with Bearer header receives initial state and subsequent mutation update
    let ws_url = format!("ws://{}/api/ws", srv.host);
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", srv.token)).unwrap(),
    );
    let ws_stream = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async(ws_req, ws_stream)
        .await
        .unwrap();
    let first_msg = ws.next().await.unwrap().unwrap().into_text().unwrap();
    let first_frame: Value = serde_json::from_str(&first_msg).unwrap();
    assert_eq!(first_frame["type"], "state");
    assert_eq!(first_frame["data"]["records"].as_array().unwrap().len(), 2);

    let (status, _, _) = srv
        .json_req(
            Method::POST,
            "/api/records/b/pin",
            &[],
            Some(json!({ "pinned": true })),
        )
        .await;
    assert_eq!(status, 200);

    let next_msg = tokio::time::timeout(std::time::Duration::from_secs(2), ws.next())
        .await
        .expect("ws update within 2s")
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let next_frame: Value = serde_json::from_str(&next_msg).unwrap();
    assert_eq!(next_frame["type"], "state");
    assert_eq!(next_frame["data"]["records"][0]["pinned"], json!(true));
}

#[tokio::test]
async fn settings_mcp_tls_baseline_conflict_wake_and_lifecycle() {
    let srv = TestServer::start(false).await;

    // Seed tlsDomains
    let (status, _, updated) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "tlsDomains": ["desktop.example.test"], "proxyEnabled": false })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(updated["tlsDomains"], json!(["desktop.example.test"]));
    assert_eq!(updated["proxyEnabled"], json!(false));

    // Stale mcpTlsBaseline returns 409 revision_conflict and preserves desktop.example.test
    let (status, _, conflict) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "tlsDomains": ["agent.example.test"], "mcpTlsBaseline": [] })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(conflict["error"]["code"], "revision_conflict");

    let (status, _, cur) = srv.json_req(Method::GET, "/api/settings", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(cur["tlsDomains"], json!(["desktop.example.test"]));

    // Matching mcpTlsBaseline succeeds
    let (status, _, ok) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({
                "tlsDomains": ["agent.example.test"],
                "mcpTlsBaseline": ["desktop.example.test"],
                "running": false
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(ok["tlsDomains"], json!(["agent.example.test"]));

    // Unknown settings key -> 400
    let (status, _, bad) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "nope": true })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad["error"]["message"], "Unknown settings");

    // Capture pause / resume endpoints
    let (status, _, paused) = srv
        .json_req(Method::POST, "/api/capture/pause", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(paused["capturePaused"], json!(true));

    let (status, _, resumed) = srv
        .json_req(Method::POST, "/api/capture/resume", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(resumed["capturePaused"], json!(false));

    // Wake when proxy disabled returns closedConnections: 0, restartedListener: false
    let (status, _, wake_res) = srv.json_req(Method::POST, "/api/wake", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(
        wake_res,
        json!({ "closedConnections": 0, "restartedListener": false })
    );
}

#[tokio::test]
async fn pending_hmac_approval_two_step_and_live_gate_flow() {
    let srv = TestServer::start(false).await;

    // Pick an ephemeral free port for proxy listener + mock origin
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = probe.local_addr().unwrap().port();
    drop(probe);

    // Start local HTTP origin
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin_router = axum::Router::new().route(
        "/hello",
        axum::routing::get(|| async { "from-primary-origin" }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(origin_listener, origin_router).await;
    });

    // Second origin for redirect edit approval
    let redirect_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_addr = redirect_listener.local_addr().unwrap();
    let redirect_router = axum::Router::new().route(
        "/hello",
        axum::routing::get(|| async { "from-redirect-origin" }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(redirect_listener, redirect_router).await;
    });

    // Configure proxy port and start proxy
    let (status, _, _) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "proxyPort": proxy_port, "proxyEnabled": true })),
        )
        .await;
    assert_eq!(status, 200);

    // Install a request breakpoint rule
    let state_snap = srv.json_req(Method::GET, "/api/state", &[], None).await.2;
    let rules_rev = state_snap["rulesRevision"].as_u64().unwrap();
    let (status, _, _) = srv
        .json_req(
            Method::PUT,
            "/api/rules",
            &[],
            Some(json!({
                "revision": rules_rev,
                "rules": [{
                    "id": "bp-1",
                    "name": "Break request",
                    "pattern": "*127.0.0.1*/hello*",
                    "method": "GET",
                    "stages": ["request"],
                    "breakpoint": true,
                    "enabled": true
                }]
            })),
        )
        .await;
    assert_eq!(status, 200);

    // Send HTTP request through the proxy listener (in background task because breakpoint pauses)
    let proxy_addr: SocketAddr = format!("127.0.0.1:{proxy_port}").parse().unwrap();
    let target_url = format!("http://{}/hello", origin_addr);
    let (resp_tx, resp_rx) = oneshot::channel::<String>();
    tokio::spawn(async move {
        let mut stream = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let req_raw = format!(
            "GET {target_url} HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req_raw.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let _ = resp_tx.send(text);
    });

    // Poll /api/pending until gate appears
    let mut gate_token = None;
    for _ in 0..40 {
        let (status, _, pending) = srv.json_req(Method::GET, "/api/pending", &[], None).await;
        assert_eq!(status, 200);
        if let Some(first) = pending["pending"].as_array().and_then(|a| a.first()) {
            gate_token = first["token"].as_str().map(str::to_string);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let token = gate_token.expect("breakpoint gate opened");

    let edited_url = format!("http://{}/hello", redirect_addr);
    let edited_value = json!({
        "url": edited_url,
        "method": "GET",
        "headers": [["Host", redirect_addr.to_string()]],
        "body": "",
        "bodyBase64": ""
    });

    // Step 1: POST /api/pending/{token}/approval
    let (status, _, preview) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/approval"),
            &[],
            Some(edited_value.clone()),
        )
        .await;
    assert_eq!(status, 200);
    let approval = &preview["approval"];
    assert_eq!(approval["kind"], "redirect");
    assert_eq!(
        approval["server"],
        format!("http://127.0.0.1:{}", redirect_addr.port())
    );
    let stamp = approval["stamp"].as_str().unwrap();

    // Missing or invalid HMAC approval must fail with 403 approval_required
    let (status, _, denied) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/resolve"),
            &[],
            Some(json!({
                "action": "continue",
                "mcp": true,
                "value": edited_value,
                "approval": stamp
            })),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(denied["error"]["code"], "approval_required");

    // Tampered edit with valid proof for original edit must also fail with 403
    let proof = srv.sign_stamp(stamp);
    let mut tampered = edited_value.clone();
    tampered["url"] = json!(format!("http://{}/hello?tamper=1", redirect_addr));
    let (status, _, denied2) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}"),
            &[],
            Some(json!({
                "action": "continue",
                "mcp": true,
                "value": tampered,
                "approval": proof
            })),
        )
        .await;
    assert_eq!(status, 403);
    assert_eq!(denied2["error"]["code"], "approval_required");

    // Step 2: Valid HMAC proof resolves gate and routes to redirected origin
    let (status, _, resolved) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/resolve"),
            &[],
            Some(json!({
                "action": "continue",
                "mcp": true,
                "value": edited_value,
                "approval": proof
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(resolved, json!({ "ok": true }));

    let http_resp = tokio::time::timeout(std::time::Duration::from_secs(3), resp_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        http_resp.contains("from-redirect-origin"),
        "expected redirected response, got: {http_resp}"
    );

    // Resolving same token again -> 409 stale_gate
    let (status, _, stale) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}"),
            &[],
            Some(json!({ "action": "drop" })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(stale["error"]["code"], "stale_gate");

    // Wake while proxy running closes idle connections and keeps listener
    let (status, _, wake_res) = srv.json_req(Method::POST, "/api/wake", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(wake_res["restartedListener"], json!(false));

    srv.state.proxy.stop(Some("test complete")).await;
}

#[tokio::test]
async fn delete_by_device_rules_folders_traffic_tools_search_fields_sessions_and_lan() {
    let srv = TestServer::start(false).await;

    // Seed records for DELETE ?device= (matches deviceId first, then device)
    let rec_local = make_record("r-local", "https://api.example.test/local", 10.0, 0);
    let mut rec_sim = make_record("r-sim", "https://api.example.test/sim", 20.0, 0);
    rec_sim.device = "127.0.0.1".to_string();
    rec_sim.device_id = Some("ios-simulator:UDID-1".to_string());
    rec_sim.device_name = Some("iPhone 16 Pro".to_string());
    let mut rec_pinned = make_record("r-pin", "https://api.example.test/pin", 30.0, 0);
    rec_pinned.pinned = Some(true);

    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(rec_local).unwrap();
        guard.save_record(rec_sim).unwrap();
        guard.save_record(rec_pinned).unwrap();
    }

    // Search GET & POST
    let (status, _, s1) = srv
        .json_req(
            Method::GET,
            "/api/search?scope=url&q=sim&mode=contains",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(s1["ids"], json!(["r-sim"]));

    let (status, _, s2) = srv
        .json_req(
            Method::POST,
            "/api/search",
            &[],
            Some(json!({
                "scope": "url",
                "q": "pin",
                "mode": "contains",
                "conditions": [{
                    "joiner": "or",
                    "scope": "url",
                    "mode": "ends_with",
                    "filter": "/local"
                }]
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(s2["ids"], json!(["r-local", "r-pin"]));

    // Custom fields + scripted field evaluation via GET /api/records/{id}/fields
    let (status, _, prod) = srv
        .json_req(
            Method::PUT,
            "/api/productivity",
            &[],
            Some(json!({
                "revision": 0,
                "config": {
                    "journey": {
                        "paths": ["$.searchId"],
                        "headers": ["x-request-id"],
                        "inventoryPath": ""
                    },
                    "fields": [{
                        "id": "f-search",
                        "name": "SearchID",
                        "locations": [{
                            "pattern": "*",
                            "method": "*",
                            "source": "request",
                            "path": "$.searchId"
                        }],
                        "script": "const onCustomField = (values) => values.map(v => 'id:' + v);"
                    }],
                    "assertions": [],
                    "views": []
                }
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(prod["revision"], 1);

    let (status, _, fields) = srv
        .json_req(Method::GET, "/api/records/r-local/fields", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(fields["id"], "r-local");
    assert_eq!(fields["fields"][0]["values"], json!(["id:search-99"]));

    // DELETE /api/records?device=127.0.0.1 deletes r-local and r-pin (effective device="127.0.0.1"),
    // keeping r-sim whose deviceId is ios-simulator:UDID-1
    let (status, _, del1) = srv
        .json_req(Method::DELETE, "/api/records?device=127.0.0.1", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(del1["deleted"], 2);
    let (status, _, _) = srv
        .json_req(Method::GET, "/api/records/r-sim", &[], None)
        .await;
    assert_eq!(status, 200);

    // Sessions: save -> list -> get -> rename -> export v2 -> import v2 -> delete
    let (status, _, saved_sess) = srv
        .json_req(
            Method::POST,
            "/api/sessions",
            &[],
            Some(json!({ "name": "Smoke Archive" })),
        )
        .await;
    assert_eq!(status, 201);
    let sess_id = saved_sess["id"].as_str().unwrap().to_string();

    let (status, _, export_ndjson) = srv
        .req(
            Method::GET,
            &format!("/api/sessions/{sess_id}/export"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);

    let (status, _, imported_sess) = srv
        .req(
            Method::POST,
            "/api/sessions/import",
            &[("Content-Type", "application/x-ndjson")],
            Some(export_ndjson),
        )
        .await;
    assert_eq!(status, 201);
    let imported_val: Value = serde_json::from_slice(&imported_sess).unwrap();
    assert_eq!(imported_val["name"], "Smoke Archive");
    assert_eq!(imported_val["recordCount"], 1);

    // export-all v1 cannot be imported as v2
    let (status, _, v1_bytes) = srv.req(Method::GET, "/api/export-all", &[], None).await;
    assert_eq!(status, 200);
    let (status, _, imp_err) = srv
        .req(
            Method::POST,
            "/api/sessions/import",
            &[("Content-Type", "application/x-ndjson")],
            Some(v1_bytes),
        )
        .await;
    assert_eq!(status, 400);
    let imp_err_json: Value = serde_json::from_slice(&imp_err).unwrap();
    assert_eq!(imp_err_json["error"]["code"], "invalid_request");

    // Rules & folders revision conflicts
    let (status, _, missing_rev) = srv
        .json_req(Method::PUT, "/api/rules", &[], Some(json!({ "rules": [] })))
        .await;
    assert_eq!(status, 428);
    assert_eq!(missing_rev["error"]["code"], "revision_required");

    let (status, _, folder) = srv
        .json_req(
            Method::POST,
            "/api/folders",
            &[],
            Some(json!({ "name": "Auth", "kind": "breakpoints" })),
        )
        .await;
    assert_eq!(status, 201);
    let folder_id = folder["id"].as_str().unwrap().to_string();

    // After folder creation, stale revision 0 fails with 409 if rules changed; test stale revision on PUT /api/rules
    let cur_rev = srv.json_req(Method::GET, "/api/rules", &[], None).await.2["revision"]
        .as_u64()
        .unwrap();
    let (status, _, rules_ok) = srv
        .json_req(
            Method::PUT,
            "/api/rules",
            &[],
            Some(json!({
                "revision": cur_rev,
                "rules": [{
                    "id": "r1",
                    "name": "One",
                    "pattern": "*",
                    "method": "*",
                    "stages": ["request"],
                    "breakpoint": true,
                    "enabled": true,
                    "folderId": folder_id
                }]
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(rules_ok["revision"], cur_rev + 1);

    let (status, _, rules_conflict) = srv
        .json_req(
            Method::PUT,
            "/api/rules",
            &[],
            Some(json!({ "revision": cur_rev, "rules": [] })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(rules_conflict["error"]["code"], "revision_conflict");
    assert_eq!(rules_conflict["rulesRevision"], cur_rev + 1);

    // Traffic tools revision conflict
    let (status, _, tt_missing) = srv
        .json_req(
            Method::PUT,
            "/api/traffic-tools",
            &[],
            Some(json!({ "config": { "mapLocalRules": [], "network": NetworkConditioner::default() } })),
        )
        .await;
    assert_eq!(status, 428);
    assert_eq!(tt_missing["error"]["code"], "revision_required");

    let mut tools = TrafficRulesConfig::default();
    tools.map_local_rules.push(MapLocalRule {
        id: "ml-1".to_string(),
        name: "Mock".to_string(),
        enabled: true,
        method: "GET".to_string(),
        pattern: "https://api.example.test/*".to_string(),
        status_code: 200,
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body_base64: base64::engine::general_purpose::STANDARD.encode(b"{}"),
        file_name: None,
        event_delays_ms: None,
    });
    let tt_rev = srv
        .json_req(Method::GET, "/api/traffic-tools", &[], None)
        .await
        .2["revision"]
        .as_u64()
        .unwrap();
    let (status, _, tt_ok) = srv
        .json_req(
            Method::PUT,
            "/api/traffic-tools",
            &[],
            Some(json!({ "revision": tt_rev, "config": tools })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(tt_ok["revision"], tt_rev + 1);

    let (status, _, tt_conflict) = srv
        .json_req(
            Method::PUT,
            "/api/traffic-tools",
            &[],
            Some(json!({ "revision": tt_rev, "config": TrafficRulesConfig::default() })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(tt_conflict["error"]["code"], "revision_conflict");
    assert_eq!(tt_conflict["trafficToolsRevision"], tt_rev + 1);

    // Codecs + decode
    let codec = CodecProfile {
        id: "b64".to_string(),
        name: "B64".to_string(),
        enabled: true,
        pattern: "*".to_string(),
        bundle_id: None,
        kind: "base64".to_string(),
        compression: "none".to_string(),
        key_format: "base64".to_string(),
        decode_source: None,
        encode_source: None,
        allow_editing: true,
    };
    let (status, _, _) = srv
        .json_req(Method::PUT, "/api/codecs", &[], Some(json!([codec])))
        .await;
    assert_eq!(status, 200);

    // LAN device approve + remove closes tracked connections
    let (status, _, lan_res) = srv
        .json_req(
            Method::POST,
            "/api/lan-devices",
            &[],
            Some(json!({ "address": "192.168.1.50", "allow": true })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(lan_res["lanDevices"], json!(["192.168.1.50"]));

    {
        let mut guard = srv.state.engine.lock();
        guard
            .lan_guard
            .register_connection("conn-lan-1", "192.168.1.50");
    }

    let (status, _, del_lan) = srv
        .json_req(Method::DELETE, "/api/lan-devices/192.168.1.50", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(del_lan["lanDevices"], json!([]));

    // CA certificate download
    let (status, hdrs, cert_bytes) = srv.req(Method::GET, "/api/certificate", &[], None).await;
    assert_eq!(status, 200);
    assert!(hdrs.get("content-disposition").is_some());
    assert!(String::from_utf8_lossy(&cert_bytes).contains("BEGIN CERTIFICATE"));

    // Fixture from r-sim
    let (status, _, fixture) = srv
        .json_req(
            Method::POST,
            "/api/records/r-sim/fixture",
            &[],
            Some(json!({ "name": "Sim Fixture" })),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(fixture["enabled"], json!(false));

    // Export curl
    let (status, _, curl_bytes) = srv
        .req(Method::GET, "/api/export/r-sim?format=curl", &[], None)
        .await;
    assert_eq!(status, 200);
    let curl_str = String::from_utf8(curl_bytes.to_vec()).unwrap();
    assert!(curl_str.contains("curl -X GET https://api.example.test/sim"));

    // Serve helper compiles & binds cleanly
    let extra_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let handle = tokio::spawn(serve_listener(extra_listener, srv.state.clone()));
    handle.abort();
}

#[tokio::test]
async fn folders_cascade_workspaces_codecs_decode_sessions_scenarios_and_replay_jobs() {
    let srv = TestServer::start(false).await;

    // Nested folders + enabled cascade + delete lifts children
    let (_, _, parent_f) = srv
        .json_req(
            Method::POST,
            "/api/folders",
            &[],
            Some(json!({ "name": "Parent", "kind": "breakpoints", "enabled": true })),
        )
        .await;
    let parent_id = parent_f["id"].as_str().unwrap().to_string();

    let (_, _, child_f) = srv
        .json_req(
            Method::POST,
            "/api/folders",
            &[],
            Some(json!({ "name": "Child", "kind": "breakpoints", "parentId": parent_id, "enabled": true })),
        )
        .await;
    let child_id = child_f["id"].as_str().unwrap().to_string();

    let cur_rev = srv.json_req(Method::GET, "/api/rules", &[], None).await.2["revision"]
        .as_u64()
        .unwrap();
    let (status, _, _) = srv
        .json_req(
            Method::PUT,
            "/api/rules",
            &[],
            Some(json!({
                "revision": cur_rev,
                "rules": [{
                    "id": "r-child",
                    "name": "ChildRule",
                    "pattern": "https://api.example.test/*",
                    "method": "GET",
                    "stages": ["request"],
                    "breakpoint": true,
                    "enabled": true,
                    "folderId": child_id
                }]
            })),
        )
        .await;
    assert_eq!(status, 200);

    // Disabling parent cascades to child folder and rule inside child folder
    let (status, _, patched) = srv
        .json_req(
            Method::PATCH,
            &format!("/api/folders/{parent_id}"),
            &[],
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(patched["enabled"], json!(false));

    let state_after = srv.json_req(Method::GET, "/api/state", &[], None).await.2;
    assert_eq!(state_after["rules"][0]["enabled"], json!(false));
    let child_state = state_after["folders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == child_id)
        .unwrap();
    assert_eq!(child_state["enabled"], json!(false));

    // Deleting parent lifts child folder to top-level (no parentId)
    let (status, _, del_f) = srv
        .json_req(
            Method::DELETE,
            &format!("/api/folders/{parent_id}"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(del_f["ok"], json!(true));
    let state_lifted = srv.json_req(Method::GET, "/api/state", &[], None).await.2;
    assert!(state_lifted["folders"][0].get("parentId").is_none());

    // Workspace snapshot GET + PUT + /api/workspaces/apply
    let (status, _, mut ws) = srv
        .json_req(Method::GET, "/api/workspace-config", &[], None)
        .await;
    assert_eq!(status, 200);
    ws["tlsDomains"] = json!(["ws.example.test"]);
    let (status, _, applied) = srv
        .json_req(Method::POST, "/api/workspaces/apply", &[], Some(ws))
        .await;
    assert_eq!(status, 200);
    assert_eq!(applied["tlsDomains"], json!(["ws.example.test"]));

    // Scenarios GET & PUT
    let (status, _, sc_put) = srv
        .json_req(
            Method::PUT,
            "/api/scenarios",
            &[],
            Some(json!({
                "rules": [{
                    "id": "sc-1",
                    "name": "ErrOnce",
                    "pattern": "*example.test*",
                    "method": "GET",
                    "enabled": true,
                    "action": "http-error-once",
                    "statusCode": 503
                }]
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(sc_put["rules"].as_array().unwrap().len(), 1);
    let (status, _, sc_get) = srv.json_req(Method::GET, "/api/scenarios", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(sc_get["rules"][0]["id"], "sc-1");

    // Codec AES-CBC + session key + decode_record
    let codec = CodecProfile {
        id: "aes-1".to_string(),
        name: "AES".to_string(),
        enabled: true,
        pattern: "*".to_string(),
        bundle_id: None,
        kind: "aes-cbc".to_string(),
        compression: "none".to_string(),
        key_format: "base64".to_string(),
        decode_source: None,
        encode_source: None,
        allow_editing: true,
    };
    let raw_key = [b'k'; 16];
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(raw_key);
    let ciphertext =
        streamglass_core::transform(&codec, "secret-payload", Some(&raw_key), true).unwrap();

    let (status, _, _) = srv
        .json_req(Method::PUT, "/api/codecs", &[], Some(json!([codec])))
        .await;
    assert_eq!(status, 200);

    let (status, _, key_res) = srv
        .json_req(
            Method::POST,
            "/api/codecs/aes-1/key",
            &[],
            Some(json!({ "key": key_b64 })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(key_res["configured"], json!(true));

    let mut rec = make_record("rec-enc", "https://api.example.test/enc", 50.0, 0);
    rec.response.as_mut().unwrap().body = ciphertext;
    let rec2 = make_record("rec-2", "https://api.example.test/two", 60.0, 0);
    let mut rec_pin = make_record("rec-pin", "https://api.example.test/pin", 70.0, 0);
    rec_pin.pinned = Some(true);
    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(rec).unwrap();
        guard.save_record(rec2).unwrap();
        guard.save_record(rec_pin).unwrap();
    }

    let (status, _, decoded) = srv
        .json_req(
            Method::POST,
            "/api/records/rec-enc/decode",
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(decoded["codecId"], "aes-1");
    assert_eq!(decoded["body"], "secret-payload");

    // Analysis & Journeys
    let (status, _, analysis) = srv
        .json_req(Method::GET, "/api/analysis?offset=0&limit=2", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(analysis["total"], 3);
    assert_eq!(analysis["nextOffset"], 2);

    let (status, _, journeys) = srv.json_req(Method::GET, "/api/journeys", &[], None).await;
    assert_eq!(status, 200);
    let search_journey = journeys["journeys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["correlationId"] == "search-99")
        .expect("search-99 journey");
    assert_eq!(search_journey["recordIds"].as_array().unwrap().len(), 3);

    // Sessions CRUD: create, list, detail, record, rename, delete
    let (status, _, sess) = srv
        .json_req(
            Method::POST,
            "/api/sessions",
            &[],
            Some(json!({ "name": "Initial" })),
        )
        .await;
    assert_eq!(status, 201);
    let sid = sess["id"].as_str().unwrap().to_string();

    let (status, _, list_s) = srv.json_req(Method::GET, "/api/sessions", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(list_s["sessions"].as_array().unwrap().len(), 1);

    let (status, _, detail_s) = srv
        .json_req(Method::GET, &format!("/api/sessions/{sid}"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(detail_s["readOnly"], json!(true));
    assert_eq!(detail_s["records"].as_array().unwrap().len(), 3);

    let (status, _, snap_rec) = srv
        .json_req(
            Method::GET,
            &format!("/api/sessions/{sid}/records/rec-enc"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(snap_rec["archiveSnapshot"], json!(true));

    let (status, _, renamed_s) = srv
        .json_req(
            Method::PATCH,
            &format!("/api/sessions/{sid}"),
            &[],
            Some(json!({ "name": "Renamed" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(renamed_s["name"], "Renamed");

    let (status, _, del_s) = srv
        .json_req(Method::DELETE, &format!("/api/sessions/{sid}"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(del_s["deleted"], sid);

    let (status, _, missing_s) = srv
        .json_req(Method::GET, &format!("/api/sessions/{sid}"), &[], None)
        .await;
    assert_eq!(status, 404);
    assert_eq!(missing_s["error"]["message"], "Saved session not found");

    // Bulk DELETE /api/records by ids & ?unpinned=1
    let (status, _, del_bulk) = srv
        .json_req(
            Method::DELETE,
            "/api/records",
            &[],
            Some(json!({ "ids": ["rec-enc"] })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(del_bulk["deleted"], 1);

    let (status, _, del_unpinned) = srv
        .json_req(Method::DELETE, "/api/records?unpinned=1", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(del_unpinned["deleted"], 1);
    let (status, _, _) = srv
        .json_req(Method::GET, "/api/records/rec-pin", &[], None)
        .await;
    assert_eq!(status, 200);

    // Replay & replay-jobs reject when proxy stopped
    let (status, _, rep_err) = srv
        .json_req(
            Method::POST,
            "/api/replay",
            &[],
            Some(json!({
                "url": "https://api.example.test/",
                "method": "GET",
                "headers": [],
                "bodyBase64": ""
            })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        rep_err["error"]["message"],
        "Start the proxy before sending a request"
    );

    let (status, _, jobs_list) = srv
        .json_req(Method::GET, "/api/replay-jobs", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(jobs_list["jobs"], json!([]));
}
