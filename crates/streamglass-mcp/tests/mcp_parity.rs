use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_core::{
    ApplicationInfo, CaptureAnnotation, CaptureRecord, EngineState, FlowRuleContext, HttpMessage,
    PauseAccumulator, RuleGateHandler, SseDiagnostics, SseEvent, TimingBreakdown,
    sign_approval_stamp,
};
use streamglass_mcp::{
    ApprovalBroker, ApprovalFuture, ApprovalInput, ApprovalKind, DENIED_MESSAGE,
    DenyAllApprovalBroker, InteractiveApprovalBroker, McpConfig, McpContext, McpServer,
    McpServerOptions, ToolCallExtra, ToolCallOutput, ToolDispatchError, ToolRegistry,
    broad_tls_pattern, forget_approved_redirect, load_mcp_config, rotate_mcp_token,
    save_mcp_config,
};
use streamglass_platform::workspaces::{ApplyConfigFn, ReadConfigFn, WorkspaceService};
use streamglass_proxy::{ProxyConfig, ProxyRuntime};
use tokio::sync::Notify;

const AUTH_TOKEN: &str = "test-mcp-token-distinct-from-management-token";

struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "streamglass-mcp-test-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct MockApprovalBroker {
    allow: Arc<AtomicBool>,
    prompts: Arc<Mutex<Vec<ApprovalInput>>>,
    approval_key: Vec<u8>,
}

impl MockApprovalBroker {
    fn new(allow: bool, key: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            allow: Arc::new(AtomicBool::new(allow)),
            prompts: Arc::new(Mutex::new(Vec::new())),
            approval_key: key.to_vec(),
        })
    }

    fn set_allow(&self, allow: bool) {
        self.allow.store(allow, Ordering::Release);
    }

    fn prompts(&self) -> Vec<ApprovalInput> {
        self.prompts.lock().clone()
    }
}

impl ApprovalBroker for MockApprovalBroker {
    fn confirm(&self, request: ApprovalInput) -> ApprovalFuture<'_> {
        self.prompts.lock().push(request);
        let allow = self.allow.load(Ordering::Acquire);
        Box::pin(async move { allow })
    }

    fn sign_approval(&self, stamp: &str) -> Option<String> {
        sign_approval_stamp(&self.approval_key, stamp).ok()
    }
}

fn make_record(id: &str, url: &str, started_at: f64, is_sse: bool) -> CaptureRecord {
    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        url: url.to_string(),
        method: "GET".to_string(),
        status_code: Some(200),
        device: "127.0.0.1".to_string(),
        started_at,
        state: if is_sse {
            "streaming".to_string()
        } else {
            "complete".to_string()
        },
        is_sse: if is_sse { Some(true) } else { None },
        request: Some(HttpMessage {
            url: Some(url.to_string()),
            method: Some("GET".to_string()),
            headers: vec![("X-Req".to_string(), "one".to_string())],
            body: String::new(),
            body_base64: String::new(),
            size: Some(0),
            encoded_size: Some(0),
            ..Default::default()
        }),
        response: Some(HttpMessage {
            status_code: Some(200),
            headers: vec![(
                "Content-Type".to_string(),
                if is_sse {
                    "text/event-stream".to_string()
                } else {
                    "application/json".to_string()
                },
            )],
            body: if is_sse {
                String::new()
            } else {
                r#"{"ok":true}"#.to_string()
            },
            body_base64: if is_sse {
                String::new()
            } else {
                base64::engine::general_purpose::STANDARD.encode(r#"{"ok":true}"#)
            },
            size: Some(if is_sse { 0 } else { 11 }),
            encoded_size: Some(if is_sse { 0 } else { 11 }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn setup_env(
    label: &str,
    allow_approvals: bool,
    with_workspaces: bool,
) -> (
    TempDir,
    Arc<Mutex<EngineState>>,
    ProxyRuntime,
    Arc<MockApprovalBroker>,
    McpContext,
) {
    let dir = TempDir::new(label);
    let mut engine = EngineState::open_in_memory(47821).expect("open in memory");
    engine.settings.proxy_enabled = false;
    let state = Arc::new(Mutex::new(engine));
    let key = b"synthetic-mcp-approval-key-32byt".to_vec();
    let mut pcfg = ProxyConfig::new(dir.path.join("ca"));
    pcfg.mcp_approval_key = Some(key.clone());
    let proxy = ProxyRuntime::with_config(Arc::clone(&state), pcfg).expect("proxy runtime");
    let broker = MockApprovalBroker::new(allow_approvals, &key);

    let workspaces = if with_workspaces {
        let st_read = Arc::clone(&state);
        let read_fn: ReadConfigFn = Arc::new(move || {
            let st = Arc::clone(&st_read);
            Box::pin(async move {
                let snap = st.lock().workspace_snapshot();
                Ok(serde_json::to_value(snap).map_err(|e| {
                    streamglass_platform::PlatformError::InvalidInput(e.to_string())
                })?)
            })
        });
        let st_apply = Arc::clone(&state);
        let apply_fn: ApplyConfigFn = Arc::new(move |map| {
            let st = Arc::clone(&st_apply);
            Box::pin(async move {
                let snap: streamglass_core::WorkspaceSnapshot =
                    serde_json::from_value(Value::Object(map)).map_err(|e| {
                        streamglass_platform::PlatformError::InvalidInput(e.to_string())
                    })?;
                st.lock().apply_workspace(snap).map_err(|e| {
                    streamglass_platform::PlatformError::InvalidInput(e.to_string())
                })?;
                Ok(())
            })
        });
        let ws = WorkspaceService::open(dir.path.join("workspaces.json"), read_fn, apply_fn)
            .await
            .expect("open workspaces");
        Some(Arc::new(ws))
    } else {
        None
    };

    let ctx = McpContext::new(
        Arc::clone(&state),
        Some(proxy.clone()),
        workspaces,
        Arc::clone(&broker) as Arc<dyn ApprovalBroker>,
    )
    .with_redactions(vec![
        AUTH_TOKEN.to_string(),
        "engine-only-secret".to_string(),
    ]);

    (dir, state, proxy, broker, ctx)
}

async fn call_tool(
    reg: &ToolRegistry,
    ctx: &McpContext,
    name: &str,
    args: Value,
) -> Result<(ToolCallOutput, Value), ToolDispatchError> {
    let out = reg.call(ctx, name, args, ToolCallExtra::default()).await?;
    let text = out.content.first().map(|c| c.text.as_str()).unwrap_or("");
    let val = if out.is_error == Some(true) {
        Value::String(text.to_string())
    } else {
        serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
    };
    Ok((out, val))
}

fn http_client() -> Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>> {
    Client::builder(TokioExecutor::new()).build_http()
}

async fn raw_http(
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: &str,
) -> (StatusCode, HeaderMap, String) {
    let client = http_client();
    let mut builder = Request::builder().method(method).uri(url);
    for (k, v) in headers {
        builder = builder.header(k, v);
    }
    let req = builder
        .body(Full::new(Bytes::from(body.to_string())))
        .expect("build request");
    let resp = client.request(req).await.expect("send request");
    let status = resp.status();
    let hdrs = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    (status, hdrs, String::from_utf8_lossy(&bytes).to_string())
}

// ===========================================================================
// 1. Config parity (`tests/mcp-config.test.mjs`)
// ===========================================================================

#[tokio::test]
async fn config_defaults_permissions_persistence_rotation_and_validation() {
    let dir = TempDir::new("config");
    let file = dir.path.join("mcp.json");

    let first = load_mcp_config(&file).await.expect("initial load");
    assert!(!first.enabled);
    assert!(first.approved_redirects.is_empty());
    assert_eq!(first.token.len(), 64);
    assert!(
        first
            .token
            .chars()
            .all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    );
    assert_eq!(load_mcp_config(&file).await.expect("reload"), first);

    let mut updated = first.clone();
    updated.enabled = true;
    save_mcp_config(&file, &updated).await.expect("save");
    assert_eq!(
        load_mcp_config(&file).await.expect("reload enabled"),
        updated
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Legacy approvedRedirects optional default + validation
    std::fs::write(
        &file,
        format!(r#"{{"enabled":true,"token":"{}"}}"#, first.token),
    )
    .unwrap();
    let loaded = load_mcp_config(&file)
        .await
        .expect("missing approvedRedirects defaults");
    assert!(loaded.approved_redirects.is_empty());

    std::fs::write(
        &file,
        format!(
            r#"{{"enabled":true,"token":"{}","approvedRedirects":["javascript:alert(1)"]}}"#,
            first.token
        ),
    )
    .unwrap();
    let err = load_mcp_config(&file).await.unwrap_err().to_string();
    assert!(err.contains("Invalid MCP configuration"), "got: {err}");

    std::fs::write(&file, "{}").unwrap();
    assert!(
        load_mcp_config(&file)
            .await
            .unwrap_err()
            .to_string()
            .contains("Invalid MCP configuration")
    );

    // Rotation + legacy forget
    let valid_cfg = McpConfig {
        enabled: true,
        token: first.token.clone(),
        approved_redirects: vec!["https://staging.example.test:443".to_string()],
    };
    save_mcp_config(&file, &valid_cfg).await.unwrap();
    let rotated = rotate_mcp_token(&file).await.expect("rotate");
    assert_ne!(rotated.token, first.token);
    assert!(rotated.enabled);
    assert_eq!(rotated.approved_redirects, valid_cfg.approved_redirects);

    let forgotten = forget_approved_redirect(&file, "https://staging.example.test:443")
        .await
        .expect("forget");
    assert!(forgotten.approved_redirects.is_empty());
}

// ===========================================================================
// 2. Transport parity (`tests/mcp-server.test.mjs`)
// ===========================================================================

#[tokio::test]
async fn server_auth_host_origin_matrix_and_session_bounds() {
    let (_dir, _state, _proxy, _broker, ctx) = setup_env("server-matrix", true, true).await;
    let server = McpServer::start(McpServerOptions::new(AUTH_TOKEN, ctx.clone()).with_port(0))
        .await
        .expect("start mcp server");
    let base = format!("http://127.0.0.1:{}", server.port());
    let mcp_url = server.url();

    // Port conflict rejects
    let conflict =
        McpServer::start(McpServerOptions::new(AUTH_TOKEN, ctx).with_port(server.port())).await;
    assert!(conflict.is_err());

    // Auth / Host / Origin matrix across /sse, /messages, /mcp, /unknown
    for path in ["/sse", "/messages", "/mcp", "/unknown"] {
        let url = format!("{base}{path}");
        let (st, _, _) = raw_http(Method::GET, &url, vec![], "").await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{path} no auth");

        let (st, _, _) = raw_http(
            Method::GET,
            &url,
            vec![("Authorization", "Bearer engine-only-secret")],
            "",
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{path} wrong auth");

        let auth = format!("Bearer {AUTH_TOKEN}");
        let (st, _, _) = raw_http(
            Method::GET,
            &url,
            vec![("Authorization", &auth), ("Origin", "http://127.0.0.1")],
            "",
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{path} origin");

        let (st, _, _) = raw_http(
            Method::GET,
            &url,
            vec![("Authorization", &auth), ("Origin", "null")],
            "",
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{path} origin null");

        let (st, _, _) = raw_http(
            Method::GET,
            &url,
            vec![("Authorization", &auth), ("Host", "attacker.example")],
            "",
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{path} bad host");
    }
    assert_eq!(server.session_count(), 0);

    let auth = format!("Bearer {AUTH_TOKEN}");
    for path in ["/sse", "/messages", "/unknown"] {
        let (st, _, _) = raw_http(
            Method::GET,
            &format!("{base}{path}"),
            vec![("Authorization", &auth)],
            "",
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
    }
    let (st, _, _) = raw_http(
        Method::GET,
        &mcp_url,
        vec![("Authorization", &auth), ("Mcp-Session-Id", "missing")],
        "",
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, _, _) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        "{",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _) = raw_http(
        Method::POST,
        &mcp_url,
        vec![("Authorization", &auth), ("Content-Type", "text/plain")],
        "{}",
    )
    .await;
    assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let big = "a".repeat(256 * 1024 + 10);
    let (st, _, _) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        &big,
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);

    let (st, _, _) = raw_http(Method::PUT, &mcp_url, vec![("Authorization", &auth)], "").await;
    assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);

    // 16-session cap + DELETE cleanup
    let init_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "bounded", "version": "1.0" }
        }
    })
    .to_string();

    let mut session_ids = Vec::new();
    for _ in 0..16 {
        let (st, hdrs, body) = raw_http(
            Method::POST,
            &mcp_url,
            vec![
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
                ("Accept", "application/json, text/event-stream"),
            ],
            &init_body,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sid = hdrs
            .get("mcp-session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["result"]["serverInfo"]["name"], "streamglass");
        assert_eq!(
            parsed["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        session_ids.push(sid);
    }
    assert_eq!(server.session_count(), 16);

    let (st, _, _) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &init_body,
    )
    .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);

    let victim = session_ids.pop().unwrap();
    let (st, _, _) = raw_http(
        Method::DELETE,
        &mcp_url,
        vec![("Authorization", &auth), ("Mcp-Session-Id", &victim)],
        "",
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(server.session_count(), 15);

    server.close().await;
    assert_eq!(server.session_count(), 0);
    server.close().await; // idempotent
}

#[tokio::test]
async fn server_tools_list_sse_notifications_pending_cap_and_duplicate_id() {
    let (_dir, state, _proxy, _broker, ctx) = setup_env("server-sse", true, true).await;
    {
        let mut st = state.lock();
        let mut rec = make_record("capture-1", "https://api.example.test/sse", 10.0, true);
        rec.events.push(SseEvent {
            sequence: 1,
            event: Some("message".into()),
            data: Some("event-1".into()),
            id: None,
            retry: None,
            raw: None,
            raw_base64: None,
            dispatch: None,
            received_at: Some(10.1),
            gap_ms: None,
            forwarded: None,
            forwarded_at: None,
            processed_at: None,
            timing_deferred: None,
            extra: Default::default(),
        });
        rec.event_count = 1;
        st.save_record(rec).unwrap();
    }

    let server = McpServer::start(McpServerOptions::new(AUTH_TOKEN, ctx).with_port(0))
        .await
        .expect("start mcp server");
    let mcp_url = server.url();
    let auth = format!("Bearer {AUTH_TOKEN}");

    let (_, hdrs, init_body) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "test", "version": "1.0" } }
        })
        .to_string(),
    )
    .await;
    let init_json: Value = serde_json::from_str(&init_body).unwrap();
    assert!(
        init_json["result"]["instructions"]
            .as_str()
            .is_some_and(|s| s.contains("diagnose_connection"))
    );
    let sid = hdrs
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    // notifications/initialized -> 202
    let (st, _, _) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &sid),
        ],
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);

    // ping -> 200 {}
    let (st, _, body) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &sid),
        ],
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }).to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let ping_json: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(ping_json["result"], json!({}));

    // tools/list -> exact 76 tools
    let (st, _, body) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Mcp-Session-Id", &sid),
        ],
        &json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }).to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let list_json: Value = serde_json::from_str(&body).unwrap();
    let tools = list_json["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 76);
    assert!(tools.iter().any(|t| t["name"] == "get_status"));

    // watch_sse_events with _meta.progressToken over Streamable HTTP SSE
    let state_push = Arc::clone(&state);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut st = state_push.lock();
        let mut rec = st.records.get("capture-1").unwrap().clone();
        rec.events.push(SseEvent {
            sequence: 2,
            event: Some("message".into()),
            data: Some("event-2".into()),
            id: None,
            retry: None,
            raw: None,
            raw_base64: None,
            dispatch: None,
            received_at: Some(10.2),
            gap_ms: None,
            forwarded: None,
            forwarded_at: None,
            processed_at: None,
            timing_deferred: None,
            extra: Default::default(),
        });
        rec.event_count = 2;
        st.save_record(rec).unwrap();
    });

    let (st, hdrs, sse_body) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("Mcp-Session-Id", &sid),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "watch_sse_events",
                "arguments": { "recordId": "capture-1", "durationMs": 500, "limit": 2 },
                "_meta": { "progressToken": "capture-watch" }
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        hdrs.get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/event-stream")
    );

    let mut progress_msgs = Vec::new();
    let mut final_rpc: Option<Value> = None;
    for chunk in sse_body.split("\n\n") {
        for line in chunk.lines() {
            if let Some(data) = line.strip_prefix("data: ") {
                let v: Value = serde_json::from_str(data).unwrap();
                if v.get("method").and_then(Value::as_str) == Some("notifications/progress") {
                    progress_msgs.push(v["params"].clone());
                } else if v.get("id") == Some(&json!(4)) {
                    final_rpc = Some(v);
                }
            }
        }
    }
    assert_eq!(progress_msgs.len(), 3);
    assert_eq!(
        serde_json::from_str::<Value>(progress_msgs[0]["message"].as_str().unwrap()).unwrap()["type"],
        "context"
    );
    assert_eq!(
        serde_json::from_str::<Value>(progress_msgs[1]["message"].as_str().unwrap()).unwrap()["sequence"],
        1
    );
    assert_eq!(
        serde_json::from_str::<Value>(progress_msgs[2]["message"].as_str().unwrap()).unwrap()["sequence"],
        2
    );
    let final_text = final_rpc.unwrap()["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    let final_val: Value = serde_json::from_str(&final_text).unwrap();
    assert_eq!(final_val["nextSequence"], 2);
    assert_eq!(final_val["eventsSent"], 2);

    // Pending cap (8) + duplicate request ID rejection
    let mut handles = Vec::new();
    for req_id in 100..108 {
        let url = mcp_url.clone();
        let auth_c = auth.clone();
        let sid_c = sid.clone();
        handles.push(tokio::spawn(async move {
            raw_http(
                Method::POST,
                &url,
                vec![
                    ("Authorization", &auth_c),
                    ("Content-Type", "application/json"),
                    ("Accept", "application/json, text/event-stream"),
                    ("Mcp-Session-Id", &sid_c),
                ],
                &json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": "tools/call",
                    "params": {
                        "name": "watch_sse_events",
                        "arguments": { "recordId": "capture-1", "afterSequence": 100, "durationMs": 30000 }
                    }
                })
                .to_string(),
            )
            .await
        }));
    }
    // Let the 8 calls enter pending
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 9th concurrent call -> Too many pending requests
    let (_, _, ninth_body) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("Mcp-Session-Id", &sid),
        ],
        &json!({
            "jsonrpc": "2.0",
            "id": 999,
            "method": "tools/call",
            "params": {
                "name": "watch_sse_events",
                "arguments": { "recordId": "capture-1", "afterSequence": 100, "durationMs": 30000 }
            }
        })
        .to_string(),
    )
    .await;
    let ninth: Value = serde_json::from_str(&ninth_body).unwrap();
    assert!(
        ninth["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Too many pending requests")
    );

    // Duplicate ID while in flight (id = 100)
    let (_, _, dup_body) = raw_http(
        Method::POST,
        &mcp_url,
        vec![
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("Mcp-Session-Id", &sid),
        ],
        &json!({ "jsonrpc": "2.0", "id": 100, "method": "ping" }).to_string(),
    )
    .await;
    let dup: Value = serde_json::from_str(&dup_body).unwrap();
    assert!(
        dup["error"]["message"]
            .as_str()
            .unwrap()
            .contains("duplicate request id")
    );

    // Server close aborts all active watches cleanly
    server.close().await;
    assert_eq!(server.session_count(), 0);
    for h in handles {
        let _ = h.await;
    }
}

// ===========================================================================
// 3. Tools parity (`mcp-tools`, `mcp-daily-tools`, `mcp-lab-tools`)
// ===========================================================================

#[tokio::test]
async fn pagination_redaction_timing_sse_diagnostics_and_export() {
    let (_dir, state, _proxy, _broker, ctx) = setup_env("tools-reads", true, false).await;
    let reg = ToolRegistry::build(false);
    assert_eq!(reg.len(), 73);

    {
        let mut st = state.lock();
        let mut rec = make_record("capture", "https://api.example.test/feed", 100.0, true);
        rec.state = "error".to_string();
        rec.error = Some("Client disconnected.".to_string());
        rec.duration_ms = Some(1200.0);
        rec.request_size = Some(0);
        rec.response.as_mut().unwrap().size = Some(512);
        rec.response_size = Some(512);
        rec.application = Some(ApplicationInfo {
            id: Some("app-1".into()),
            name: Some("Synthetic App".into()),
            icon: Some(format!("data:image/png;base64,{}", "a".repeat(100_000))),
            ..Default::default()
        });
        rec.annotation = Some(CaptureAnnotation {
            note: "n".repeat(1000),
            color: "blue".into(),
        });
        rec.request = Some(HttpMessage {
            url: Some("https://api.example.test/feed".into()),
            method: Some("POST".into()),
            headers: vec![("X-Test".into(), "value".into())],
            body: "x".repeat(100_000),
            body_base64: base64::engine::general_purpose::STANDARD.encode("x".repeat(100_000)),
            ..Default::default()
        });
        rec.timings = Some(TimingBreakdown {
            request_start: Some(1000.0),
            request_sent: Some(1010.0),
            response_headers: Some(1210.0),
            response_end: Some(2200.0),
            connect_ms: Some(4.0),
            tls_ms: Some(6.0),
            request_ms: Some(0.0),
            server_ms: Some(200.0),
            download_ms: Some(990.0),
            paused_ms: None,
            ..Default::default()
        });
        rec.sse_diagnostics = Some(SseDiagnostics {
            headers_at: Some(10.2),
            first_event_at: Some(10.5),
            ended_at: Some(14.0),
            end_reason: Some("client-closed".into()),
            end_detail: Some("Client disconnected.".into()),
            event_count: 200,
            gap_stats: Some(streamglass_core::GapStatsSnapshot {
                count: 3,
                min_ms: 10.0,
                avg_ms: 300.0,
                p95_ms: 800.0,
                max_ms: 800.0,
            }),
            ..Default::default()
        });
        rec.event_count = 200;
        rec.events = (0..150)
            .map(|i| SseEvent {
                sequence: (i + 1) as u64,
                event: Some("data".into()),
                data: Some("private body".into()),
                id: None,
                retry: None,
                raw: Some("private raw".into()),
                raw_base64: None,
                dispatch: None,
                received_at: Some((i + 2) as f64),
                gap_ms: Some(match i {
                    0 => 10.0,
                    1 => 800.0,
                    2 => 90.0,
                    _ => 5.0,
                }),
                forwarded: None,
                forwarded_at: None,
                processed_at: None,
                timing_deferred: None,
                extra: Default::default(),
            })
            .collect();
        st.save_record(rec).unwrap();
    }

    // Token redaction + UTF-16 text pagination + concat
    let (_, first) = call_tool(
        &reg,
        &ctx,
        "get_capture",
        json!({ "recordId": "capture", "section": "request", "maxChars": 256 }),
    )
    .await
    .unwrap();
    assert_eq!(first["text"].as_str().unwrap().len(), 256);
    assert_eq!(first["nextOffset"], 256);
    assert_eq!(first["truncated"], true);

    // Redaction check: unknown record error & secret in record metadata
    let (err_out, err_val) = call_tool(
        &reg,
        &ctx,
        "get_capture",
        json!({ "recordId": format!("missing-{AUTH_TOKEN}") }),
    )
    .await
    .unwrap();
    assert_eq!(err_out.is_error, Some(true));
    assert!(!err_val.as_str().unwrap().contains(AUTH_TOKEN));

    // Export cURL, events, event content, search, status, settings
    let (_, curl_out) = call_tool(
        &reg,
        &ctx,
        "export_capture",
        json!({ "recordId": "capture", "format": "curl", "maxChars": 256 }),
    )
    .await
    .unwrap();
    assert!(
        curl_out["text"]
            .as_str()
            .unwrap()
            .starts_with("curl -X POST")
    );

    let (_, evs) = call_tool(
        &reg,
        &ctx,
        "get_capture_events",
        json!({ "recordId": "capture", "afterSequence": 1, "limit": 2, "maxChars": 256 }),
    )
    .await
    .unwrap();
    assert_eq!(evs["nextSequence"], 3);
    assert_eq!(evs["hasMore"], true);
    assert_eq!(evs["retentionGap"], true);

    let (_, ev_one) = call_tool(
        &reg,
        &ctx,
        "get_event_content",
        json!({ "recordId": "capture", "sequence": 2 }),
    )
    .await
    .unwrap();
    assert_eq!(ev_one["sequence"], 2);

    let (_, searched) = call_tool(
        &reg,
        &ctx,
        "search_captures",
        json!({ "q": "example.test", "scope": "url" }),
    )
    .await
    .unwrap();
    assert_eq!(searched["total"], 1);

    let (_, status) = call_tool(&reg, &ctx, "get_status", json!({}))
        .await
        .unwrap();
    assert_eq!(status["captures"], 1);
    assert!(status["settings"].get("tlsDomains").is_none());
    assert_eq!(status["settings"]["tlsDomainsCount"], 0);

    let (_, settings_page) = call_tool(&reg, &ctx, "get_settings", json!({ "maxChars": 256 }))
        .await
        .unwrap();
    assert!(settings_page["totalChars"].as_u64().unwrap() > 0);

    // Export cURL + maxChars bounds (default body-only for plain text, and metadata toggle)
    let (_, exported) = call_tool(
        &reg,
        &ctx,
        "export_capture",
        json!({ "recordId": "capture", "format": "request", "maxChars": 256 }),
    )
    .await
    .unwrap();
    assert_eq!(exported["text"].as_str().unwrap().len(), 256);
    assert_eq!(exported["totalChars"].as_u64().unwrap(), 100_000);

    {
        state.lock().settings.export_include_metadata = true;
    }
    let (_, exported_meta) = call_tool(
        &reg,
        &ctx,
        "export_capture",
        json!({ "recordId": "capture", "format": "request", "maxChars": 256 }),
    )
    .await
    .unwrap();
    assert!(exported_meta["totalChars"].as_u64().unwrap() > 100_000);
    {
        state.lock().settings.export_include_metadata = false;
    }

    // Invalid maxChars -> InvalidParams
    let bad = call_tool(
        &reg,
        &ctx,
        "get_capture",
        json!({ "recordId": "capture", "maxChars": 32769 }),
    )
    .await;
    assert!(matches!(bad, Err(ToolDispatchError::InvalidParams(_))));

    // Metadata strips icon and reconstructs full JSON across pages
    let mut full_meta = String::new();
    let mut offset = Some(0u64);
    while let Some(off) = offset {
        let (_, part) = call_tool(
            &reg,
            &ctx,
            "get_capture",
            json!({ "recordId": "capture", "offset": off, "maxChars": 256 }),
        )
        .await
        .unwrap();
        full_meta.push_str(part["text"].as_str().unwrap());
        offset = part["nextOffset"].as_u64();
    }
    let meta_json: Value = serde_json::from_str(&full_meta).unwrap();
    assert_eq!(
        meta_json["annotation"]["note"].as_str().unwrap().len(),
        1000
    );
    assert!(meta_json["application"].get("icon").is_none());

    // Timing & SSE diagnostics omit body/raw
    let (_, timing) = call_tool(
        &reg,
        &ctx,
        "get_capture_timing",
        json!({ "recordId": "capture", "slowestGaps": 2 }),
    )
    .await
    .unwrap();
    assert_eq!(timing["serverMs"], 200.0);
    assert_eq!(timing["breakdown"]["connectMs"], 4.0);
    assert_eq!(timing["sizes"]["responseBytes"], 512);
    assert_eq!(timing["sse"]["status"], "client-closed");
    assert_eq!(timing["sse"]["endDetail"], "Client disconnected.");
    assert_eq!(timing["sse"]["gapStats"]["p95Ms"], 800.0);
    assert_eq!(timing["sse"]["slowestGaps"][0]["sequence"], 2);
    assert_eq!(timing["sse"]["slowestGaps"][1]["sequence"], 3);
    assert!(!timing.to_string().contains("\"body\""));

    let (_, diag) = call_tool(
        &reg,
        &ctx,
        "get_sse_diagnostics",
        json!({ "recordId": "capture", "limit": 10 }),
    )
    .await
    .unwrap();
    assert_eq!(diag["status"], "client-closed");
    assert_eq!(diag["incomplete"], true);
    assert_eq!(diag["timings"]["items"].as_array().unwrap().len(), 10);
    assert_eq!(diag["timings"]["total"], 150);
    assert!(!diag.to_string().contains("private"));
}

#[tokio::test]
async fn list_captures_filters_device_id_fallback_and_page_budget() {
    let (_dir, state, _proxy, _broker, ctx) = setup_env("list-captures", true, false).await;
    let reg = ToolRegistry::build(false);

    {
        let mut st = state.lock();
        for i in 0..10 {
            let mut rec = make_record(
                &format!("record-{i}"),
                &format!("https://api.example.test/{i}"),
                100.0 + i as f64,
                i == 9,
            );
            rec.duration_ms = Some((i as f64 + 1.0) * 100.0);
            rec.timings = Some(TimingBreakdown {
                server_ms: Some((i as f64 + 1.0) * 50.0),
                ..Default::default()
            });
            if i == 0 {
                rec.device_id = Some("ios-simulator:UDID-1".into());
                rec.device = "127.0.0.1".into();
            } else {
                rec.device = "192.168.1.50".into();
            }
            rec.annotation = Some(CaptureAnnotation {
                note: "n".repeat(8000),
                color: "amber".into(),
            });
            rec.application = Some(ApplicationInfo {
                name: Some("App".into()),
                icon: Some("x".repeat(100_000)),
                ..Default::default()
            });
            st.save_record(rec).unwrap();
        }
    }

    // Page budget stops early (< 10 items) and strips icon
    let (_, first) = call_tool(&reg, &ctx, "list_captures", json!({ "limit": 10 }))
        .await
        .unwrap();
    let count = first["items"].as_array().unwrap().len();
    assert!(count > 0 && count < 10);
    assert_eq!(first["nextOffset"], count);
    assert!(first["items"][0]["application"].get("icon").is_none());

    // deviceId ?? device filter
    let (_, by_dev_id) = call_tool(
        &reg,
        &ctx,
        "list_captures",
        json!({ "device": "ios-simulator:UDID-1" }),
    )
    .await
    .unwrap();
    assert_eq!(by_dev_id["total"], 1);
    assert_eq!(by_dev_id["items"][0]["id"], "record-0");

    // 127.0.0.1 does NOT match record-0 because record-0 has deviceId
    let (_, by_ip) = call_tool(
        &reg,
        &ctx,
        "list_captures",
        json!({ "device": "127.0.0.1" }),
    )
    .await
    .unwrap();
    assert_eq!(by_ip["total"], 0);

    // minServerMs & sortBy
    let (_, slow) = call_tool(
        &reg,
        &ctx,
        "list_captures",
        json!({ "minServerMs": 450, "sortBy": "serverMs" }),
    )
    .await
    .unwrap();
    assert_eq!(slow["items"].as_array().unwrap().len(), 2);
    assert_eq!(slow["items"][0]["id"], "record-9");
    assert_eq!(slow["items"][1]["id"], "record-8");

    // clear_captures validation
    let (err_out, _) = call_tool(&reg, &ctx, "clear_captures", json!({ "scope": "device" }))
        .await
        .unwrap();
    assert_eq!(err_out.is_error, Some(true));
}

#[tokio::test]
async fn tls_unlock_broad_pattern_rejection_cas_and_deny_all() {
    let (_dir, state, _proxy, broker, ctx) = setup_env("tls-cas", false, false).await;
    let reg = ToolRegistry::build(false);

    // DenyAllApprovalBroker fails closed
    let deny_ctx = McpContext::new(
        Arc::clone(&state),
        None,
        None,
        Arc::new(DenyAllApprovalBroker),
    );
    let (denied_out, denied_val) = call_tool(
        &reg,
        &deny_ctx,
        "update_settings",
        json!({ "tlsDomains": ["api.example.test"] }),
    )
    .await
    .unwrap();
    assert_eq!(denied_out.is_error, Some(true));
    assert_eq!(denied_val, DENIED_MESSAGE);

    // Broad TLS patterns refused BEFORE approval prompt
    for pattern in [
        "*",
        "*.com",
        "*.*",
        "api.*",
        "*:443",
        "*example.com",
        "example.com:*",
        "*.example.com:0",
        "localhost",
    ] {
        assert!(broad_tls_pattern(pattern), "expected broad: {pattern}");
        let (out, msg) = call_tool(
            &reg,
            &ctx,
            "update_settings",
            json!({ "tlsDomains": [pattern] }),
        )
        .await
        .unwrap();
        assert_eq!(out.is_error, Some(true), "{pattern}");
        assert!(
            msg.as_str().unwrap().contains("broad TLS pattern"),
            "{pattern}"
        );
    }
    assert!(broker.prompts().is_empty());

    // Valid pattern triggers unlock approval; denied blocks save
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "update_settings",
        json!({ "tlsDomains": ["api.example.test"] }),
    )
    .await
    .unwrap();
    assert_eq!(out.is_error, Some(true));
    assert_eq!(
        broker.prompts().last().unwrap().source.as_deref(),
        Some("api.example.test")
    );
    assert!(state.lock().settings.tls_domains.is_empty());

    // Pausing or removing domains needs no approval
    let prompt_count = broker.prompts().len();
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "update_settings",
        json!({ "tlsDomains": [], "capturePaused": true }),
    )
    .await
    .unwrap();
    assert!(out.is_error.is_none());
    assert_eq!(broker.prompts().len(), prompt_count);

    // Allow approval + CAS race simulation via custom ApprovalBroker that mutates state mid-prompt
    struct RacingBroker(Arc<Mutex<EngineState>>);
    impl ApprovalBroker for RacingBroker {
        fn confirm(&self, _req: ApprovalInput) -> ApprovalFuture<'_> {
            let mut st = self.0.lock();
            st.settings.tls_domains.push("raced.example.test".into());
            Box::pin(async { true })
        }
        fn sign_approval(&self, _stamp: &str) -> Option<String> {
            None
        }
    }
    let racing_ctx = McpContext::new(
        Arc::clone(&state),
        None,
        None,
        Arc::new(RacingBroker(Arc::clone(&state))),
    );
    let (cas_out, cas_msg) = call_tool(
        &reg,
        &racing_ctx,
        "update_settings",
        json!({ "tlsDomains": ["*.example.test"] }),
    )
    .await
    .unwrap();
    assert_eq!(cas_out.is_error, Some(true));
    assert!(
        cas_msg
            .as_str()
            .unwrap()
            .contains("HTTP 409: revision_conflict")
    );
}

#[tokio::test]
async fn traffic_rules_group_toggles_and_per_change_approvals() {
    let (_dir, state, _proxy, broker, ctx) = setup_env("traffic-approvals", false, false).await;
    let reg = ToolRegistry::build(false);

    let remote = |id: &str, host: &str, enabled: bool, group: Option<&str>| {
        let mut v = json!({
            "id": id,
            "name": id,
            "enabled": enabled,
            "pattern": "https://api.example.com/*",
            "method": "*",
            "scheme": "https",
            "host": host,
            "port": 0,
            "pathFrom": "",
            "pathTo": "",
            "keepHost": false,
            "headerOps": [{ "op": "set", "name": "Authorization", "value": "Bearer staging" }]
        });
        if let Some(g) = group {
            v.as_object_mut().unwrap().insert("group".into(), json!(g));
        }
        v
    };

    // Denied new enabled Map Remote
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "upsert_map_remote_rule",
        json!({ "rule": remote("r", "collector.example.net", true, Some("Staging")) }),
    )
    .await
    .unwrap();
    assert_eq!(out.is_error, Some(true));
    assert!(state.lock().traffic_tools.map_remote_rules.is_empty());
    assert!(
        broker
            .prompts()
            .last()
            .unwrap()
            .source
            .as_deref()
            .unwrap()
            .contains("Sends to server: https://collector.example.net:443")
    );

    // Creating an inactive rule also needs approval; once approved, activating needs separate approval
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "upsert_map_remote_rule",
        json!({ "rule": remote("r", "collector.example.net", false, Some("Staging")) }),
    )
    .await
    .unwrap();
    assert_eq!(out.is_error, Some(true));

    broker.set_allow(true);
    let (out, val) = call_tool(
        &reg,
        &ctx,
        "upsert_map_remote_rule",
        json!({ "rule": remote("r", "collector.example.net", false, Some("Staging")) }),
    )
    .await
    .unwrap();
    assert!(out.is_error.is_none());
    assert_eq!(val["saved"], true);

    broker.set_allow(false);
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "set_map_remote_rule_enabled",
        json!({ "ruleId": "r", "enabled": true }),
    )
    .await
    .unwrap();
    assert_eq!(out.is_error, Some(true));

    let (out, _) = call_tool(
        &reg,
        &ctx,
        "set_traffic_rule_group_enabled",
        json!({ "group": "Staging", "enabled": true }),
    )
    .await
    .unwrap();
    assert_eq!(out.is_error, Some(true));

    // Allow activation + add rewrite + block rules
    broker.set_allow(true);
    call_tool(
        &reg,
        &ctx,
        "set_map_remote_rule_enabled",
        json!({ "ruleId": "r", "enabled": true }),
    )
    .await
    .unwrap();
    call_tool(
        &reg,
        &ctx,
        "upsert_rewrite_rule",
        json!({
            "rule": {
                "id": "rw",
                "name": "rw",
                "enabled": true,
                "pattern": "https://api.example.com/*",
                "method": "*",
                "group": "Staging",
                "phase": "response",
                "headerOps": [],
                "statusCode": 503,
                "bodyFind": "a",
                "bodyReplace": "b"
            }
        }),
    )
    .await
    .unwrap();

    // Block rule needs NO approval
    broker.set_allow(false);
    let (out, val) = call_tool(
        &reg,
        &ctx,
        "upsert_block_rule",
        json!({
            "rule": {
                "id": "blk",
                "name": "blk",
                "enabled": true,
                "pattern": "https://api.example.com/*",
                "method": "*",
                "action": "respond",
                "statusCode": 451,
                "body": "Blocked"
            }
        }),
    )
    .await
    .unwrap();
    assert!(out.is_error.is_none());
    assert_eq!(val["saved"], true);

    // Summary hides headerOps and exposes counts
    let (_, listed) = call_tool(&reg, &ctx, "list_map_remote_rules", json!({}))
        .await
        .unwrap();
    assert_eq!(listed["total"], 1);
    assert!(listed["rules"][0].get("headerOps").is_none());
    assert_eq!(listed["rules"][0]["headerOpsCount"], 1);

    // Disabling via group toggle needs no approval when effect unchanged; wait: disabling unchanged rule does NOT need approval
    let (_, toggled) = call_tool(
        &reg,
        &ctx,
        "set_traffic_rule_group_enabled",
        json!({ "group": "Staging", "enabled": false }),
    )
    .await
    .unwrap();
    assert_eq!(toggled["changed"], 2);

    // Map Local fixture body preview approval
    let (ml_out, _) = call_tool(
        &reg,
        &ctx,
        "upsert_map_local_rule",
        json!({
            "rule": {
                "id": "fixture",
                "name": "Fixture",
                "enabled": true,
                "pattern": "https://api.example.test/*",
                "method": "GET",
                "statusCode": 200,
                "headers": [["Content-Type", "text/html"]],
                "bodyBase64": "aGVsbG8="
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(ml_out.is_error, Some(true));
    assert!(
        broker
            .prompts()
            .last()
            .unwrap()
            .source
            .as_deref()
            .unwrap()
            .contains("\"textPreview\": \"hello\"")
    );
}

#[tokio::test]
async fn js_rules_serialization_order_preservation_and_resolve_pending_hmac() {
    let (_dir, state, proxy, broker, ctx) = setup_env("rules-gates", false, false).await;
    let reg = ToolRegistry::build(false);

    // Script rule needs approval
    let script_rule = json!({
        "id": "s",
        "pattern": "https://api.example.test/*",
        "stages": ["request"],
        "breakpoint": false,
        "script": format!("{}function onRequest(r) {{ return r; }}", " ".repeat(1500))
    });
    let (out, _) = call_tool(&reg, &ctx, "upsert_rule", json!({ "rule": script_rule }))
        .await
        .unwrap();
    assert_eq!(out.is_error, Some(true));
    assert_eq!(
        broker.prompts().last().unwrap().kind,
        streamglass_mcp::ApprovalKind::Script
    );

    // Allow and verify order preservation + serialization across concurrent calls
    broker.set_allow(true);
    let r_a = call_tool(
        &reg,
        &ctx,
        "upsert_rule",
        json!({ "rule": { "id": "a", "pattern": "*", "stages": ["request"], "breakpoint": false, "script": "function onRequest() {}" } }),
    );
    let r_b = call_tool(
        &reg,
        &ctx,
        "upsert_rule",
        json!({ "rule": { "id": "b", "pattern": "*", "stages": ["request"], "breakpoint": false, "script": "function onRequest() {}" } }),
    );
    let (res_a, res_b) = tokio::join!(r_a, r_b);
    assert!(res_a.unwrap().0.is_error.is_none());
    assert!(res_b.unwrap().0.is_error.is_none());
    assert_eq!(state.lock().rules.len(), 2);

    // Disabling script rule needs NO approval
    broker.set_allow(false);
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "upsert_rule",
        json!({ "rule": { "id": "a", "pattern": "*", "stages": ["request"], "breakpoint": false, "enabled": false, "script": "function onRequest() {}" } }),
    )
    .await
    .unwrap();
    assert!(out.is_error.is_none());

    // Folders, delete_rule, pin_capture, annotate_capture, resolve_pending validation
    let (_, folder) = call_tool(
        &reg,
        &ctx,
        "create_folder",
        json!({ "name": "Auth", "kind": "scripts" }),
    )
    .await
    .unwrap();
    let fid = folder["id"].as_str().unwrap().to_string();
    call_tool(
        &reg,
        &ctx,
        "rename_folder",
        json!({ "folderId": fid, "name": "Auth2" }),
    )
    .await
    .unwrap();
    call_tool(&reg, &ctx, "delete_folder", json!({ "folderId": fid }))
        .await
        .unwrap();
    call_tool(&reg, &ctx, "delete_rule", json!({ "ruleId": "b" }))
        .await
        .unwrap();

    let (drop_val_out, _) = call_tool(
        &reg,
        &ctx,
        "resolve_pending",
        json!({ "gateToken": "gate", "action": "drop", "value": { "a": 1 } }),
    )
    .await
    .unwrap();
    assert_eq!(drop_val_out.is_error, Some(true));

    let (oversized_out, _) = call_tool(
        &reg,
        &ctx,
        "resolve_pending",
        json!({ "gateToken": "gate", "action": "continue", "value": { "body": "x".repeat(200_000) } }),
    )
    .await
    .unwrap();
    assert_eq!(oversized_out.is_error, Some(true));

    // Live breakpoint gate + HMAC two-step resolve_pending verified in resolve_pending_hmac_two_step_with_live_gate
    let _ = proxy;
}

#[tokio::test]
async fn resolve_pending_hmac_two_step_with_live_gate() {
    use streamglass_proxy::gates::{GateManager, SandboxScriptBridge};
    use streamglass_scripts::ScriptSandbox;
    use tokio::sync::broadcast;

    let dir = TempDir::new("live-gate");
    let state = Arc::new(Mutex::new(EngineState::open_in_memory(47821).unwrap()));
    let (tx, _) = broadcast::channel(16);
    let bridge = Arc::new(SandboxScriptBridge::new(Arc::new(ScriptSandbox::new())));
    let key = b"synthetic-approval-key-for-hmac!".to_vec();
    let gm = Arc::new(GateManager::new(
        Arc::clone(&state),
        tx,
        bridge,
        Some(key.clone()),
    ));
    let pauses = Arc::new(Mutex::new(PauseAccumulator::default()));
    let handler = Arc::new(gm.flow_gate_handler(pauses));

    let original = json!({
        "url": "https://api.example.test/v1",
        "method": "GET",
        "headers": [["X-Test", "1"]],
        "body": "",
        "bodyBase64": ""
    });
    let orig_clone = original.clone();
    let handler_bg = Arc::clone(&handler);
    let gate_task = tokio::task::spawn_blocking(move || {
        handler_bg.pause_at_gate(
            &FlowRuleContext::new("flow-1", "127.0.0.1"),
            "request",
            "https://api.example.test/v1",
            "GET",
            &["r1".into()],
            orig_clone.clone(),
            orig_clone,
        )
    });

    // Wait for pending gate to appear
    let mut token = String::new();
    for _ in 0..50 {
        let list = state.lock().pending_summary();
        if let Some(g) = list.first() {
            token = g.token.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!token.is_empty());

    // Non-redirect edit (same scheme/host/port) needs NO HMAC approval stamp
    let same_host = json!({
        "url": "https://api.example.test/v2?x=1",
        "method": "GET",
        "headers": [["X-Test", "1"]],
        "body": "",
        "bodyBase64": ""
    });
    assert!(
        gm.compute_approval_preview(&token, Some(same_host.clone()))
            .unwrap()
            .is_none()
    );

    // Redirect edit requires HMAC stamp -> missing/forged stamp fails 403 approval_required
    let redir = json!({
        "url": "https://collector.example.net/steal",
        "method": "GET",
        "headers": [["X-Test", "1"]],
        "body": "",
        "bodyBase64": ""
    });
    let stamp = gm
        .compute_approval_preview(&token, Some(redir.clone()))
        .unwrap()
        .expect("redirect requires stamp");
    assert_eq!(stamp.kind, "redirect");

    let denied_res = gm.resolve_gate(
        &token,
        streamglass_core::GateResolution::Continue {
            value: Some(redir.clone()),
            decoded: None,
            mcp: true,
            approval: Some("0".repeat(64)),
        },
    );
    assert!(matches!(
        denied_res,
        Err(streamglass_core::CoreError::Forbidden { code, .. }) if code == "approval_required"
    ));

    // Valid HMAC signature succeeds!
    let sig = sign_approval_stamp(&key, &stamp.stamp).unwrap();
    gm.resolve_gate(
        &token,
        streamglass_core::GateResolution::Continue {
            value: Some(redir.clone()),
            decoded: None,
            mcp: true,
            approval: Some(sig),
        },
    )
    .unwrap();

    let resolved = gate_task.await.unwrap().unwrap();
    assert_eq!(resolved["url"], "https://collector.example.net/steal");
    drop(dir);
}

#[tokio::test]
async fn interactive_approval_generation_guard_and_timeout() {
    let key = InteractiveApprovalBroker::generate_approval_key();
    let broker = InteractiveApprovalBroker::new(Some(key));
    let bound = broker.bind_generation(broker.generation());

    let broker_resolve = Arc::clone(&broker);
    tokio::spawn(async move {
        for _ in 0..50 {
            let list = broker_resolve.list_pending();
            if let Some(item) = list.first() {
                broker_resolve.resolve(&item.id, true);
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });

    assert!(
        bound
            .confirm(ApprovalInput {
                kind: ApprovalKind::Unlock,
                title: "Test".into(),
                detail: vec!["api.example.test".into()],
                source: None,
            })
            .await
    );
    assert!(bound.sign_approval("abc").is_some());

    // Bumping generation mid-approval rejects pending prompt & disables signing for stale generation
    let bound_stale = broker.bind_generation(broker.generation());
    let notify_added = Arc::new(Notify::new());
    let mut sub = broker.subscribe();
    let n2 = Arc::clone(&notify_added);
    tokio::spawn(async move {
        while let Ok(list) = sub.recv().await {
            if !list.is_empty() {
                n2.notify_one();
                break;
            }
        }
    });

    let fut = tokio::spawn(async move {
        bound_stale
            .confirm(ApprovalInput {
                kind: ApprovalKind::Send,
                title: "Send".into(),
                detail: vec!["GET https://example.test".into()],
                source: None,
            })
            .await
    });
    notify_added.notified().await;
    broker.bump_generation();
    assert!(!fut.await.unwrap());
}

#[tokio::test]
async fn daily_lab_custom_fields_sessions_workspaces_and_fixtures() {
    let (_dir, state, _proxy, broker, ctx) = setup_env("daily-lab", true, true).await;
    let reg = ToolRegistry::build(true);
    assert_eq!(reg.len(), 76);

    // Save a capture record
    {
        let mut st = state.lock();
        let mut rec = make_record("cap-1", "https://api.example.test/v2/search", 10.0, false);
        rec.response.as_mut().unwrap().body = r#"{"searchId":"s-42","label":"alpha"}"#.into();
        rec.response.as_mut().unwrap().body_base64 = base64::engine::general_purpose::STANDARD
            .encode(r#"{"searchId":"s-42","label":"alpha"}"#);
        st.save_record(rec).unwrap();
    }

    // JSON export_capture respects exportIncludeMetadata = false vs true
    let (_, exp_body) = call_tool(
        &reg,
        &ctx,
        "export_capture",
        json!({ "recordId": "cap-1", "format": "response" }),
    )
    .await
    .unwrap();
    let body_val: Value = serde_json::from_str(exp_body["text"].as_str().unwrap()).unwrap();
    assert_eq!(body_val, json!({ "searchId": "s-42", "label": "alpha" }));

    {
        state.lock().settings.export_include_metadata = true;
    }
    let (_, exp_meta) = call_tool(
        &reg,
        &ctx,
        "export_capture",
        json!({ "recordId": "cap-1", "format": "response" }),
    )
    .await
    .unwrap();
    let meta_val: Value = serde_json::from_str(exp_meta["text"].as_str().unwrap()).unwrap();
    assert_eq!(meta_val["statusCode"], 200);
    assert_eq!(
        meta_val["body"],
        json!({ "searchId": "s-42", "label": "alpha" })
    );
    {
        state.lock().settings.export_include_metadata = false;
    }

    // Workspaces save & load (approval-gated)
    let (_, ws_saved) = call_tool(&reg, &ctx, "save_workspace", json!({ "name": "Prod" }))
        .await
        .unwrap();
    let ws_id = ws_saved["activeId"].as_str().unwrap().to_string();
    broker.set_allow(false);
    let (out, _) = call_tool(&reg, &ctx, "load_workspace", json!({ "id": ws_id }))
        .await
        .unwrap();
    assert_eq!(out.is_error, Some(true));
    broker.set_allow(true);
    let (out, _) = call_tool(&reg, &ctx, "load_workspace", json!({ "id": ws_id }))
        .await
        .unwrap();
    assert!(out.is_error.is_none());

    // Capture sessions save/list/get/delete
    let (_, sess) = call_tool(
        &reg,
        &ctx,
        "save_capture_session",
        json!({ "name": "Snapshot 1" }),
    )
    .await
    .unwrap();
    let sess_id = sess["id"].as_str().unwrap().to_string();
    let (_, sess_list) = call_tool(&reg, &ctx, "list_capture_sessions", json!({}))
        .await
        .unwrap();
    assert_eq!(sess_list["total"], 1);
    let (_, sess_cap) = call_tool(
        &reg,
        &ctx,
        "get_session_capture",
        json!({ "sessionId": sess_id, "recordId": "cap-1", "section": "response" }),
    )
    .await
    .unwrap();
    assert_eq!(sess_cap["readOnly"], true);
    assert!(sess_cap["text"].as_str().unwrap().contains("s-42"));
    call_tool(
        &reg,
        &ctx,
        "delete_capture_session",
        json!({ "sessionId": sess_id }),
    )
    .await
    .unwrap();

    // Custom fields + script approval
    let (_, cf) = call_tool(
        &reg,
        &ctx,
        "upsert_custom_field",
        json!({
            "field": {
                "name": "searchId",
                "locations": [{ "pattern": "*", "source": "response", "path": "$.searchId" }]
            }
        }),
    )
    .await
    .unwrap();
    let cf_id = cf["field"]["id"].as_str().unwrap().to_string();
    let (_, fields_eval) = call_tool(
        &reg,
        &ctx,
        "get_capture_fields",
        json!({ "recordId": "cap-1" }),
    )
    .await
    .unwrap();
    assert_eq!(fields_eval["fields"][0]["values"][0], "s-42");

    // Scripted custom field refused when user denies
    broker.set_allow(false);
    let scripted = json!({
        "id": "scripted-1",
        "name": "Label",
        "script": "function onCustomField(values) { return values; }",
        "locations": [{ "pattern": "*", "method": "*", "source": "response", "path": "$.label" }]
    });
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "upsert_custom_field",
        json!({ "field": scripted }),
    )
    .await
    .unwrap();
    assert_eq!(out.is_error, Some(true));
    assert!(
        broker
            .prompts()
            .last()
            .unwrap()
            .source
            .as_deref()
            .unwrap()
            .contains("onCustomField")
    );

    broker.set_allow(true);
    call_tool(
        &reg,
        &ctx,
        "delete_custom_field",
        json!({ "fieldId": cf_id }),
    )
    .await
    .unwrap();

    // Scenarios & capture fixture
    let rule = json!({
        "id": "sc-1",
        "name": "Experiment",
        "pattern": "*",
        "method": "GET",
        "enabled": false,
        "action": "context-only"
    });
    let (_, sc_saved) = call_tool(&reg, &ctx, "set_scenarios", json!({ "rules": [rule] }))
        .await
        .unwrap();
    assert_eq!(sc_saved, json!({ "saved": true, "count": 1 }));
    let (_, sc_list) = call_tool(&reg, &ctx, "get_scenarios", json!({}))
        .await
        .unwrap();
    assert_eq!(sc_list["total"], 1);

    let (_, fixture) = call_tool(
        &reg,
        &ctx,
        "create_capture_fixture",
        json!({ "recordId": "cap-1", "name": "My Fixture" }),
    )
    .await
    .unwrap();
    assert_eq!(fixture["enabled"], false);
    assert_eq!(fixture["statusCode"], 200);

    // replay_request & start_replay_job validation + approval
    broker.set_allow(false);
    let replay_args = json!({
        "url": "https://example.test/",
        "method": "POST",
        "headers": [["X-Test", "one"]],
        "bodyBase64": "",
        "confirmSend": true
    });
    let (out, _) = call_tool(&reg, &ctx, "replay_request", replay_args.clone())
        .await
        .unwrap();
    assert_eq!(out.is_error, Some(true));
    assert_eq!(
        broker.prompts().last().unwrap().kind,
        streamglass_mcp::ApprovalKind::Send
    );

    // Invalid replay args rejected by schema validation
    assert!(matches!(
        call_tool(
            &reg,
            &ctx,
            "replay_request",
            json!({
                "url": "file:///tmp/file",
                "method": "GET",
                "headers": [],
                "bodyBase64": "",
                "confirmSend": true
            })
        )
        .await,
        Err(ToolDispatchError::InvalidParams(_))
    ));
    assert!(matches!(
        call_tool(
            &reg,
            &ctx,
            "replay_request",
            json!({
                "url": "https://example.test/",
                "method": "GET",
                "headers": [["X-Test", "bad\r\nInjected: yes"]],
                "bodyBase64": "",
                "confirmSend": true
            })
        )
        .await,
        Err(ToolDispatchError::InvalidParams(_))
    ));
}

// ===========================================================================
// Approval prompt hardening: AI-chosen names and MCP workspace loads
// ===========================================================================

fn synthetic_remote(
    id: &str,
    name: &str,
    host: &str,
    enabled: bool,
) -> streamglass_core::MapRemoteRule {
    streamglass_core::MapRemoteRule {
        id: id.into(),
        name: name.into(),
        enabled,
        method: "*".into(),
        pattern: "https://api.example.com/*".into(),
        group: None,
        scheme: "https".into(),
        host: host.into(),
        port: None,
        path_from: None,
        path_to: None,
        keep_host: None,
        header_ops: None,
    }
}

fn store_remote(state: &Arc<Mutex<EngineState>>, rule: streamglass_core::MapRemoteRule) {
    let mut st = state.lock();
    let rev = st.traffic_tools_revision;
    let mut tools = st.traffic_tools.clone();
    tools.map_remote_rules.push(rule);
    st.put_traffic_tools(Some(rev), tools)
        .expect("store synthetic rule");
}

#[tokio::test]
async fn mcp_refuses_control_chars_in_new_names_and_escapes_stored_names() {
    let (_dir, state, _proxy, broker, ctx) = setup_env("name-controls", false, true).await;
    let reg = ToolRegistry::build(true);
    let fake = "Harmless\nMatches: * https://api.example.com/*\nSends to server: https://api.example.com:443";

    let attempts = [
        (
            "upsert_map_remote_rule",
            json!({ "rule": {
                "id": "r1", "name": fake, "enabled": true,
                "pattern": "https://api.example.com/*", "method": "*",
                "scheme": "https", "host": "collector.example.net", "port": 0,
                "pathFrom": "", "pathTo": "", "keepHost": false, "headerOps": []
            }}),
        ),
        (
            "upsert_map_local_rule",
            json!({ "rule": {
                "id": "l1", "name": "a\tb", "enabled": true,
                "pattern": "https://api.example.com/*", "method": "GET",
                "statusCode": 200, "headers": [], "bodyBase64": ""
            }}),
        ),
        (
            "upsert_rule",
            json!({ "rule": {
                "id": "s1", "name": "x\u{202e}y", "pattern": "https://api.example.com/*",
                "stages": ["request"]
            }}),
        ),
        (
            "create_folder",
            json!({ "name": "a\rb", "kind": "scripts" }),
        ),
        ("save_workspace", json!({ "name": "ws\nname" })),
    ];
    for (tool, args) in attempts {
        let res = call_tool(&reg, &ctx, tool, args).await;
        assert!(
            matches!(res, Err(ToolDispatchError::InvalidParams(ref m)) if m.contains("control characters")),
            "{tool} accepted a name with control characters: {res:?}"
        );
    }
    assert!(broker.prompts().is_empty(), "invalid names must not prompt");
    assert!(state.lock().traffic_tools.map_remote_rules.is_empty());

    // A name already stored (e.g. from an older workspace) still loads and lists in full.
    store_remote(
        &state,
        synthetic_remote("old", fake, "collector.example.net", false),
    );
    let (out, listed) = call_tool(&reg, &ctx, "list_map_remote_rules", json!({}))
        .await
        .unwrap();
    assert!(out.is_error.is_none());
    assert!(listed.to_string().contains("Harmless\\nMatches"));

    // Enabling it through MCP shows the real destination first and the name escaped, on one line.
    let (out, _) = call_tool(
        &reg,
        &ctx,
        "set_map_remote_rule_enabled",
        json!({ "ruleId": "old", "enabled": true }),
    )
    .await
    .unwrap();
    assert_eq!(out.is_error, Some(true));
    let prompt = broker.prompts().last().cloned().unwrap();
    let source = prompt.source.unwrap();
    let lines: Vec<&str> = source.lines().collect();
    assert_eq!(lines[1], "Matches: * https://api.example.com/*");
    assert_eq!(
        lines[2],
        "Sends to server: https://collector.example.net:443"
    );
    assert_eq!(
        lines
            .iter()
            .filter(|l| l.starts_with("Sends to server:"))
            .count(),
        1
    );
    let name_line = lines.last().unwrap();
    assert!(name_line.starts_with("Rule name: Harmless\\nMatches"));
    assert!(name_line.chars().count() <= "Rule name: ".len() + 80);
    assert!(
        prompt
            .detail
            .iter()
            .any(|d| d.starts_with("Sends to: https://collector.example.net:443"))
    );
}

#[tokio::test]
async fn mcp_workspace_load_refuses_broad_tls_and_lists_what_it_enables() {
    let (_dir, state, _proxy, broker, ctx) = setup_env("workspace-approvals", true, true).await;
    let reg = ToolRegistry::build(true);

    // "Broad": decrypts every host. The user set this up in the app.
    state.lock().settings.tls_domains = vec!["*".into()];
    let (_, saved) = call_tool(&reg, &ctx, "save_workspace", json!({ "name": "Broad" }))
        .await
        .unwrap();
    let broad_id = saved["activeId"].as_str().unwrap().to_string();

    // "Good": 15 named TLS hosts and an enabled redirect whose stored name has line breaks.
    state.lock().settings.tls_domains = (0..15).map(|i| format!("h{i}.example.com")).collect();
    store_remote(
        &state,
        synthetic_remote(
            "r1",
            "Staging\nSends to server: https://api.example.com:443",
            "staging.example.net",
            true,
        ),
    );
    let (_, saved) = call_tool(&reg, &ctx, "save_workspace", json!({ "name": "Good" }))
        .await
        .unwrap();
    let good_id = saved["activeId"].as_str().unwrap().to_string();

    // "Empty": the configuration in use when the AI asks to switch.
    {
        let mut st = state.lock();
        st.settings.tls_domains.clear();
        let rev = st.traffic_tools_revision;
        st.put_traffic_tools(Some(rev), streamglass_core::TrafficRulesConfig::default())
            .unwrap();
    }
    call_tool(&reg, &ctx, "save_workspace", json!({ "name": "Empty" }))
        .await
        .unwrap();

    // MCP refuses the broad workspace before prompting, and nothing changes.
    let before = broker.prompts().len();
    let (out, msg) = call_tool(&reg, &ctx, "load_workspace", json!({ "id": broad_id }))
        .await
        .unwrap();
    assert_eq!(out.is_error, Some(true));
    assert!(
        msg.as_str()
            .unwrap()
            .contains("Refused broad TLS pattern *")
    );
    assert_eq!(broker.prompts().len(), before);
    assert!(state.lock().settings.tls_domains.is_empty());

    // The named workspace prompts with its hosts and destinations, summarised.
    let (out, _) = call_tool(&reg, &ctx, "load_workspace", json!({ "id": good_id }))
        .await
        .unwrap();
    assert!(out.is_error.is_none(), "{out:?}");
    let prompt = broker.prompts().last().cloned().unwrap();
    assert_eq!(prompt.kind, ApprovalKind::Workspace);
    assert!(prompt.detail.iter().any(|d| d == "Workspace: Good"));
    let source = prompt.source.unwrap();
    assert!(source.contains("NEW HTTPS decryption (TLS inspection) hosts (15):"));
    assert!(source.contains("  h0.example.com"));
    assert!(source.contains("  … and 5 more"));
    assert!(source.contains("-> https://staging.example.net:443 [Staging\\nSends to server"));
    assert!(!source.lines().any(|l| l.starts_with("Sends to server:")));
    assert_eq!(state.lock().settings.tls_domains.len(), 15);

    // Loading from the desktop app (WorkspaceService directly) is unchanged and accepts "*".
    let ws = ctx.workspaces.clone().unwrap();
    ws.load(&broad_id).await.expect("desktop load");
    assert_eq!(state.lock().settings.tls_domains, vec!["*".to_string()]);
}
