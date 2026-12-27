//! End-to-end integration tests for `RealEngineBridge` and the `--headless` binary.

use std::io::{BufRead as _, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto as server_auto;
use serde_json::{Value, json};
use streamglass_app::{AppRuntime, AppRuntimeOptions, RealEngineBridge, parse_cli_args};
use streamglass_core::{
    BlockRule, CaptureAnnotation, CaptureRecord, CodecProfile, GateResolution, RULE_BUNDLE_FORMAT,
    RULE_BUNDLE_VERSION, Rule, RuleImportSummary, SettingsUpdate, TrafficRulesConfig,
};
use streamglass_platform::instance_lock::InstanceLock;
use streamglass_platform::runner::CommandOutput;
use streamglass_platform::runner::testing::MockCommandRunner;
use streamglass_ui::bridge::{
    BridgeError, ExportKind, RuleKind, SearchRequest, UiBackendBridge, UiEvent, parse_codec_decode,
    ui_event_channel,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use uuid::Uuid;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-app-e2e-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.as_mut().and_then(|c| c.stdout.take())
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let child = self.child.as_mut().expect("child already consumed");
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().expect("try_wait child") {
                self.child = None;
                return status;
            }
            if start.elapsed() >= timeout {
                let _ = child.kill();
                let status = child.wait().expect("wait killed child");
                self.child = None;
                panic!("child process did not exit cleanly within {timeout:?} (killed: {status})");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn full_body(bytes: impl Into<Bytes>) -> BoxBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

async fn spawn_upstream_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind upstream");
    let addr = listener.local_addr().expect("upstream local_addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let path = req.uri().path().to_string();
                    match path.as_str() {
                        "/hello" | "/items" | "/paused" => {
                            let body = if path == "/items" {
                                r#"{"items":[1,2,3]}"#
                            } else {
                                r#"{"ok":true,"source":"upstream"}"#
                            };
                            Ok::<_, std::io::Error>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("Content-Type", "application/json")
                                    .body(full_body(body))
                                    .unwrap(),
                            )
                        }
                        "/events" => {
                            let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
                            tokio::spawn(async move {
                                let _ = tx
                                    .send(Ok(Frame::data(Bytes::from(
                                        "event: tick\ndata: {\"n\":1}\n\n",
                                    ))))
                                    .await;
                                tokio::time::sleep(Duration::from_millis(20)).await;
                                let _ = tx
                                    .send(Ok(Frame::data(Bytes::from(
                                        "event: tick\ndata: {\"n\":2}\n\n",
                                    ))))
                                    .await;
                            });
                            let body = ReceiverFrameStream { rx }.boxed();
                            Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header("Content-Type", "text/event-stream")
                                .header("Cache-Control", "no-cache")
                                .body(body)
                                .unwrap())
                        }
                        _ => Ok(Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(full_body("not found"))
                            .unwrap()),
                    }
                });
                let _ = server_auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    addr
}

struct ReceiverFrameStream {
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
}

impl hyper::body::Body for ReceiverFrameStream {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            std::task::Poll::Ready(Some(Ok(frame))) => std::task::Poll::Ready(Some(Ok(frame))),
            std::task::Poll::Ready(Some(Err(e))) => std::task::Poll::Ready(Some(Err(e))),
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

async fn send_via_proxy(proxy_addr: SocketAddr, target_url: &str) -> (StatusCode, Bytes) {
    let parsed: http::Uri = target_url.parse().expect("valid target uri");
    let authority = parsed.authority().expect("uri authority").to_string();
    let stream = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to proxy");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("http1 handshake with proxy");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(target_url)
        .header("Host", authority)
        .header("Connection", "close")
        .body(Empty::<Bytes>::new())
        .expect("build proxy request");
    let resp = sender.send_request(req).await.expect("send via proxy");
    let status = resp.status();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect proxy response body")
        .to_bytes();
    (status, bytes)
}

async fn http_call(
    addr: SocketAddr,
    method: Method,
    path_and_query: &str,
    headers: &[(&str, &str)],
    body: Option<Bytes>,
) -> (StatusCode, http::HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr)
        .await
        .expect("connect to local server");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut builder = Request::builder()
        .method(method)
        .uri(path_and_query)
        .header("Host", addr.to_string())
        .header("Connection", "close");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let req = builder
        .body(Full::new(body.unwrap_or_default()))
        .expect("build http request");
    let resp = sender.send_request(req).await.expect("send http request");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect http response")
        .to_bytes();
    (status, resp_headers, bytes)
}

#[test]
fn cli_flags_parse_cleanly() {
    let parsed = parse_cli_args([
        "--headless",
        "--data-dir",
        "/tmp/sg-test",
        "--proxy-port=0",
        "--api-port",
        "47900",
        "--mcp-port=0",
        "--enable-mcp",
        "--no-instance-lock",
    ])
    .expect("parse cli flags");
    assert!(parsed.headless);
    assert_eq!(parsed.data_dir, Some(PathBuf::from("/tmp/sg-test")));
    assert_eq!(parsed.proxy_port, Some(0));
    assert_eq!(parsed.api_port, Some(47900));
    assert_eq!(parsed.mcp_port, Some(0));
    assert!(parsed.enable_mcp);
    assert!(parsed.no_instance_lock);
    assert!(!parsed.version);
}

#[test]
fn real_engine_bridge_in_process_e2e() {
    let dir = TempDir::new("bridge-e2e");
    let mock_runner = MockCommandRunner::from_sync(|_prog, _args, _env| Ok(CommandOutput::ok("")));

    let opts = AppRuntimeOptions {
        headless: true,
        data_dir: Some(dir.path.clone()),
        proxy_port: Some(0),
        api_port: Some(0),
        mcp_port: Some(0),
        enable_mcp: false,
        acquire_instance_lock: true,
        disable_update_check: true,
        disable_power_monitor: true,
        command_runner: Some(Arc::new(mock_runner.clone())),
    };

    let runtime = AppRuntime::start(opts).expect("start AppRuntime");
    let proxy_addr = runtime.proxy_addr().expect("proxy should be listening");

    // Single-instance lock must block a second acquire while AppRuntime is running.
    let second_lock = InstanceLock::try_acquire(runtime.data_dir().join("streamglass.lock"))
        .expect("try_acquire second lock");
    assert!(second_lock.is_none(), "instance lock should be held");

    let bridge = RealEngineBridge::new(runtime.clone());
    let (sink, rx) = ui_event_channel();
    bridge.subscribe(sink);

    assert_eq!(
        bridge.about_info().unwrap().version,
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(bridge.update_status(true).unwrap(), None);

    // Separate client Tokio runtime so RealEngineBridge calls stay synchronous (matching GPUI).
    let client_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build client tokio runtime");
    let upstream_addr = client_rt.block_on(spawn_upstream_server());

    // 1. Capture pause / pass-through / resume
    let paused = bridge.toggle_capture().expect("pause capture");
    assert!(paused.proxy_running);
    assert!(paused.settings.capture_paused);

    let (status, body) = client_rt.block_on(send_via_proxy(
        proxy_addr,
        &format!("http://{upstream_addr}/paused"),
    ));
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("upstream"));
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        bridge.snapshot().unwrap().records.is_empty(),
        "paused proxy must pass through without recording captures"
    );

    let resumed = bridge.toggle_capture().expect("resume capture");
    assert!(!resumed.settings.capture_paused);

    // 2. Live HTTP proxy capture + reactive UiEvent + detail + search + export
    let (status, body) = client_rt.block_on(send_via_proxy(
        proxy_addr,
        &format!("http://{upstream_addr}/items?page=1"),
    ));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), br#"{"items":[1,2,3]}"#);

    let record_id = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snap = bridge.snapshot().expect("snapshot");
            if let Some(row) = snap
                .records
                .iter()
                .find(|r| r.url.contains("/items") && r.state == "complete")
            {
                break row.id.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for captured record"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    };

    let drained = rx.drain();
    assert!(
        drained
            .iter()
            .any(|ev| matches!(ev, UiEvent::StateUpdated(_))),
        "expected StateUpdated UiEvent after capture"
    );

    let detail = bridge
        .get_record_detail(record_id.clone())
        .expect("get_record_detail")
        .expect("record exists");
    assert_eq!(detail.method, "GET");
    assert!(detail.url.contains("/items?page=1"));
    assert_eq!(
        detail.response.as_ref().map(|r| r.body.as_str()),
        Some(r#"{"items":[1,2,3]}"#)
    );

    let search = bridge
        .search(SearchRequest {
            scope: "url".into(),
            mode: "contains".into(),
            query: "items".into(),
            conditions: Vec::new(),
        })
        .expect("search");
    assert_eq!(search.ids, vec![record_id.clone()]);

    bridge.pin_record(record_id.clone(), true).unwrap();
    bridge
        .annotate_record(
            record_id.clone(),
            CaptureAnnotation {
                note: "checked".into(),
                color: "blue".into(),
            },
        )
        .unwrap();
    let analysis = bridge.get_record_analysis(record_id.clone()).unwrap();
    assert_eq!(
        analysis.get("id").and_then(Value::as_str),
        Some(record_id.as_str())
    );
    assert!(
        bridge
            .curl_command(record_id.clone())
            .unwrap()
            .contains("/items?page=1")
    );
    let redacted = bridge
        .export_record(record_id.clone(), ExportKind::Redacted)
        .unwrap();
    assert!(String::from_utf8_lossy(&redacted.bytes).contains("/items?page=1"));

    let exported_default = bridge
        .export_record(record_id.clone(), ExportKind::Response)
        .expect("export response default");
    // `{ID}_{timestamp}_{endpoint}_response.json`, numbered rather than named after the UUID.
    let name = &exported_default.suggested_name;
    assert!(name.ends_with("_items_response.json"), "{name}");
    assert!(!name.starts_with(&record_id), "{name}");
    assert!(
        name.split('_')
            .next()
            .is_some_and(|id| id.parse::<u64>().is_ok()),
        "{name}"
    );
    let exported_body_only: Value =
        serde_json::from_slice(&exported_default.bytes).expect("parse default response export");
    assert_eq!(exported_body_only, json!({ "items": [1, 2, 3] }));

    bridge
        .settings_update(SettingsUpdate {
            export_include_metadata: Some(true),
            ..Default::default()
        })
        .expect("enable exportIncludeMetadata");
    let exported_meta = bridge
        .export_record(record_id.clone(), ExportKind::Response)
        .expect("export response with metadata");
    let exported_with_meta: Value =
        serde_json::from_slice(&exported_meta.bytes).expect("parse metadata response export");
    assert_eq!(exported_with_meta["statusCode"], 200);
    assert_eq!(exported_with_meta["body"], json!({ "items": [1, 2, 3] }));
    bridge
        .settings_update(SettingsUpdate {
            export_include_metadata: Some(false),
            ..Default::default()
        })
        .expect("restore exportIncludeMetadata");

    // 3. Rules save + 409 conflict
    let rules_rev = bridge.snapshot().unwrap().rules_revision;
    let next_rules_rev = bridge
        .save_rules(
            RuleKind::Breakpoints,
            vec![Rule {
                id: "bp-1".into(),
                pattern: "http://*/items*".into(),
                method: "GET".into(),
                stages: vec!["request".into()],
                script: None,
                breakpoint: Some(true),
                enabled: Some(true),
                order: None,
                folder_id: None,
                extra: Default::default(),
            }],
            rules_rev,
        )
        .expect("save rules");
    assert_eq!(next_rules_rev, rules_rev + 1);
    let conflict = bridge.save_rules(RuleKind::Breakpoints, Vec::new(), rules_rev);
    assert!(
        matches!(conflict, Err(BridgeError::Conflict(_))),
        "expected Conflict for stale rules_revision, got {conflict:?}"
    );

    let import_rev = bridge.snapshot().unwrap().rules_revision;
    let imported = bridge
        .rules_import(vec![json!({
            "format": RULE_BUNDLE_FORMAT,
            "version": RULE_BUNDLE_VERSION,
            "rules": [
                {
                    "name": "Shared BP",
                    "pattern": "http://*/shared-bp*",
                    "method": "GET",
                    "stages": ["request"],
                    "breakpoint": true
                },
                {
                    "name": "Shared Script",
                    "pattern": "http://*/shared-script*",
                    "method": "POST",
                    "stages": ["request"],
                    "breakpoint": false,
                    "script": "async function onRequest(c,u,r){return r;}"
                }
            ]
        })])
        .expect("import rules");
    assert_eq!(
        imported,
        RuleImportSummary {
            breakpoints: 1,
            scripts: 1
        }
    );
    let snap_after_import = bridge.snapshot().unwrap();
    assert_eq!(snap_after_import.rules_revision, import_rev + 1);
    assert_eq!(snap_after_import.rules.len(), 3);
    assert!(
        snap_after_import
            .rules
            .iter()
            .filter(|r| r.id != "bp-1")
            .all(|r| r.enabled == Some(false)),
        "imported rules must default to disabled"
    );

    // 4. Traffic tools save + conflict
    let tools_rev = bridge.snapshot().unwrap().traffic_tools_revision;
    let mut tools: TrafficRulesConfig = bridge.get_traffic_tools().unwrap();
    tools.block_rules.push(BlockRule {
        id: "blk-1".into(),
        name: "Block analytics".into(),
        enabled: true,
        method: "*".into(),
        pattern: "https://analytics.example.test/*".into(),
        group: None,
        action: "respond".into(),
        status_code: 403,
        body: None,
    });
    let next_tools_rev = bridge
        .save_traffic_tools(tools.clone(), tools_rev)
        .expect("save traffic tools");
    assert_eq!(next_tools_rev, tools_rev + 1);
    assert!(matches!(
        bridge.save_traffic_tools(tools, tools_rev),
        Err(BridgeError::Conflict(_))
    ));

    // 5. Settings mcpTlsBaseline CAS
    bridge
        .settings_update(SettingsUpdate {
            tls_domains: Some(vec!["api.example.test".into()]),
            ..Default::default()
        })
        .expect("seed tls_domains");
    let stale_cas = bridge.settings_update(SettingsUpdate {
        tls_domains: Some(vec!["wrong.example.test".into()]),
        mcp_tls_baseline: Some(vec!["outdated.example.test".into()]),
        ..Default::default()
    });
    assert!(
        matches!(stale_cas, Err(BridgeError::Conflict(_))),
        "expected Conflict for mismatched mcpTlsBaseline, got {stale_cas:?}"
    );
    let updated_settings = bridge
        .settings_update(SettingsUpdate {
            tls_domains: Some(vec!["api.example.test".into(), "cdn.example.test".into()]),
            mcp_tls_baseline: Some(vec!["api.example.test".into()]),
            ..Default::default()
        })
        .expect("CAS update succeeds");
    assert_eq!(
        updated_settings.settings.tls_domains,
        vec!["api.example.test", "cdn.example.test"]
    );

    // 6. Workspace save/load
    let ws1 = bridge
        .workspaces_save(None, "Alpha".into())
        .expect("save Alpha");
    let alpha_id = ws1.active_id.expect("Alpha active id");
    bridge
        .settings_update(SettingsUpdate {
            tls_domains: Some(vec!["beta.example.test".into()]),
            ..Default::default()
        })
        .expect("mutate tls_domains for Beta");
    let ws2 = bridge
        .workspaces_save(None, "Beta".into())
        .expect("save Beta");
    assert_ne!(ws2.active_id.as_deref(), Some(alpha_id.as_str()));
    let loaded = bridge
        .workspaces_load(alpha_id.clone())
        .expect("load Alpha");
    assert_eq!(loaded.active_id, Some(alpha_id));
    assert_eq!(
        bridge.snapshot().unwrap().settings.settings.tls_domains,
        vec!["api.example.test", "cdn.example.test"]
    );

    // 7. MCP enable / rotate-token / disable
    let mcp0 = bridge.mcp_status().unwrap();
    assert!(!mcp0.enabled);
    assert!(!mcp0.running);

    let mcp1 = bridge.mcp_set_enabled(true).expect("enable mcp");
    assert!(mcp1.enabled);
    assert!(mcp1.running);
    assert!(mcp1.url.starts_with("http://127.0.0.1:"));
    let cfg1 = bridge.mcp_copy_config().unwrap();

    let mcp2 = bridge.mcp_rotate_token().expect("rotate mcp token");
    assert!(mcp2.enabled);
    assert!(mcp2.running);
    let cfg2 = bridge.mcp_copy_config().unwrap();
    assert_ne!(cfg1, cfg2);

    let mcp3 = bridge.mcp_set_enabled(false).expect("disable mcp");
    assert!(!mcp3.enabled);
    assert!(!mcp3.running);

    // 8. Graceful shutdown
    runtime.shutdown();
    assert!(!runtime.proxy().is_running());
    assert!(!bridge.mcp_status().unwrap().running);
    let reacquired = InstanceLock::try_acquire(runtime.data_dir().join("streamglass.lock"))
        .expect("reacquire lock after shutdown");
    assert!(
        reacquired.is_some(),
        "instance lock should be released on shutdown"
    );

    // Verify no live networksetup/security/adb commands were issued outside MockCommandRunner.
    assert!(
        !mock_runner.argvs().iter().any(|argv| argv
            .first()
            .is_some_and(|p| p.contains("networksetup") || p.contains("security"))),
        "unexpected macOS system proxy or keychain modification in test"
    );
}

#[test]
fn headless_binary_roundtrip_e2e() {
    let dir = TempDir::new("headless-bin");
    let bin_path = env!("CARGO_BIN_EXE_streamglass");

    let mut child = ChildGuard::new(
        Command::new(bin_path)
            .args([
                "--headless",
                "--proxy-port",
                "0",
                "--api-port",
                "0",
                "--mcp-port",
                "0",
                "--enable-mcp",
                "--no-instance-lock",
            ])
            .env("STREAMGLASS_DATA_DIR", &dir.path)
            .env("STREAMGLASS_DISABLE_UPDATE_CHECK", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn streamglass --headless"),
    );

    let stdout = child.take_stdout().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let n = reader.read_line(&mut ready_line).expect("read stdout line");
        if n > 0 && !ready_line.trim().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for headless readiness line"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let ready: Value = serde_json::from_str(ready_line.trim()).expect("valid ready JSON");
    assert_eq!(ready.get("status").and_then(Value::as_str), Some("ready"));
    let proxy_addr: SocketAddr = ready
        .get("proxyAddr")
        .and_then(Value::as_str)
        .expect("proxyAddr")
        .parse()
        .expect("proxyAddr SocketAddr");
    let api_addr: SocketAddr = ready
        .get("apiAddr")
        .and_then(Value::as_str)
        .expect("apiAddr")
        .parse()
        .expect("apiAddr SocketAddr");
    let api_token = ready
        .get("apiToken")
        .and_then(Value::as_str)
        .expect("apiToken")
        .to_string();
    let mcp_addr: SocketAddr = ready
        .get("mcpAddr")
        .and_then(Value::as_str)
        .expect("mcpAddr")
        .parse()
        .expect("mcpAddr SocketAddr");
    let data_dir = PathBuf::from(
        ready
            .get("dataDir")
            .and_then(Value::as_str)
            .expect("dataDir"),
    );

    let mcp_json_raw = std::fs::read_to_string(data_dir.join("mcp.json")).expect("read mcp.json");
    let mcp_json: Value = serde_json::from_str(&mcp_json_raw).expect("parse mcp.json");
    assert_eq!(mcp_json.get("enabled").and_then(Value::as_bool), Some(true));
    let mcp_token = mcp_json
        .get("token")
        .and_then(Value::as_str)
        .expect("mcp.json token")
        .to_string();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio rt");

    rt.block_on(async {
        let upstream_addr = spawn_upstream_server().await;

        // 1. Proxy a real local HTTP/1.1 request
        let (status_hello, body_hello) =
            send_via_proxy(proxy_addr, &format!("http://{upstream_addr}/hello")).await;
        assert_eq!(status_hello, StatusCode::OK);
        assert_eq!(body_hello.as_ref(), br#"{"ok":true,"source":"upstream"}"#);

        // 2. Proxy a real streaming SSE response
        let (status_sse, body_sse) =
            send_via_proxy(proxy_addr, &format!("http://{upstream_addr}/events")).await;
        assert_eq!(status_sse, StatusCode::OK);
        let sse_text = String::from_utf8_lossy(&body_sse);
        assert!(sse_text.contains(r#"data: {"n":1}"#));
        assert!(sse_text.contains(r#"data: {"n":2}"#));

        let api_auth = format!("Bearer {api_token}");
        let api_headers = [("Authorization", api_auth.as_str())];

        // 3. Query /api/state until both records complete
        let (etag, instance, revision, sse_record_id) = {
            let poll_deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let (st, _, raw) =
                    http_call(api_addr, Method::GET, "/api/state", &api_headers, None).await;
                assert_eq!(st, StatusCode::OK);
                let state_val: Value = serde_json::from_slice(&raw).expect("parse /api/state");
                let records = state_val
                    .get("records")
                    .and_then(Value::as_array)
                    .expect("records array");
                let hello_done = records.iter().any(|r| {
                    r["url"].as_str().is_some_and(|u| u.ends_with("/hello"))
                        && r["state"] == "complete"
                });
                let sse_done = records.iter().find(|r| {
                    r["url"].as_str().is_some_and(|u| u.ends_with("/events"))
                        && r["state"] == "complete"
                        && r["eventCount"].as_u64() == Some(2)
                });
                if hello_done && let Some(sse_row) = sse_done {
                    break (
                        state_val["etag"].as_str().unwrap().to_string(),
                        state_val["instance"].as_str().unwrap().to_string(),
                        state_val["revision"].as_u64().unwrap(),
                        sse_row["id"].as_str().unwrap().to_string(),
                    );
                }
                assert!(
                    Instant::now() < poll_deadline,
                    "timed out waiting for /api/state completion"
                );
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        };

        // 4. Query /api/state?etag=... and /api/state?since=...
        let (st_etag, _, raw_etag) = http_call(
            api_addr,
            Method::GET,
            &format!("/api/state?etag={etag}"),
            &api_headers,
            None,
        )
        .await;
        assert_eq!(st_etag, StatusCode::OK);
        let etag_val: Value = serde_json::from_slice(&raw_etag).unwrap();
        assert_eq!(etag_val["unchanged"], json!(true));
        assert_eq!(etag_val["etag"], json!(etag));

        let (st_since, _, raw_since) = http_call(
            api_addr,
            Method::GET,
            &format!("/api/state?since={instance}:{revision}"),
            &api_headers,
            None,
        )
        .await;
        assert_eq!(st_since, StatusCode::OK);
        let since_val: Value = serde_json::from_slice(&raw_since).unwrap();
        assert_eq!(since_val["delta"], json!(true));
        assert_eq!(since_val["rows"], json!([]));

        // 5. Query /api/records/{id}?compact=1&afterEvent=0
        let (st_detail, _, raw_detail) = http_call(
            api_addr,
            Method::GET,
            &format!("/api/records/{sse_record_id}?compact=1&afterEvent=0"),
            &api_headers,
            None,
        )
        .await;
        assert_eq!(st_detail, StatusCode::OK);
        let detail_val: Value = serde_json::from_slice(&raw_detail).unwrap();
        assert_eq!(detail_val["isSSE"], json!(true));
        assert_eq!(detail_val["eventsFrom"], json!(0));
        assert_eq!(detail_val["events"].as_array().map(|a| a.len()), Some(2));

        // 6. MCP initialize + tools/list (>= 72) + tools/call get_status & list_captures
        let mcp_auth = format!("Bearer {mcp_token}");
        let init_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "e2e-test", "version": "1.0" }
            }
        }))
        .unwrap();
        let (st_init, hdr_init, raw_init) = http_call(
            mcp_addr,
            Method::POST,
            "/mcp",
            &[
                ("Authorization", mcp_auth.as_str()),
                ("Content-Type", "application/json"),
            ],
            Some(Bytes::from(init_body)),
        )
        .await;
        assert_eq!(st_init, StatusCode::OK);
        let session_id = hdr_init
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .expect("mcp-session-id header")
            .to_string();
        let init_val: Value = serde_json::from_slice(&raw_init).unwrap();
        assert_eq!(
            init_val["result"]["serverInfo"]["name"],
            json!("streamglass")
        );

        let list_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }))
        .unwrap();
        let (st_list, _, raw_list) = http_call(
            mcp_addr,
            Method::POST,
            "/mcp",
            &[
                ("Authorization", mcp_auth.as_str()),
                ("Content-Type", "application/json"),
                ("Mcp-Session-Id", session_id.as_str()),
            ],
            Some(Bytes::from(list_body)),
        )
        .await;
        assert_eq!(st_list, StatusCode::OK);
        let list_val: Value = serde_json::from_slice(&raw_list).unwrap();
        let tools_len = list_val["result"]["tools"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0);
        assert!(
            tools_len >= 72,
            "expected at least 72 MCP tools, got {tools_len}"
        );

        let status_call_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "get_status", "arguments": {} }
        }))
        .unwrap();
        let (st_status_call, _, raw_status_call) = http_call(
            mcp_addr,
            Method::POST,
            "/mcp",
            &[
                ("Authorization", mcp_auth.as_str()),
                ("Content-Type", "application/json"),
                ("Mcp-Session-Id", session_id.as_str()),
            ],
            Some(Bytes::from(status_call_body)),
        )
        .await;
        assert_eq!(st_status_call, StatusCode::OK);
        let status_rpc: Value = serde_json::from_slice(&raw_status_call).unwrap();
        assert_ne!(status_rpc["result"]["isError"], json!(true));
        let status_text = status_rpc["result"]["content"][0]["text"]
            .as_str()
            .expect("get_status text");
        let status_parsed: Value = serde_json::from_str(status_text).unwrap();
        assert_eq!(status_parsed["settings"]["proxyRunning"], json!(true));

        let captures_call_body = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "list_captures", "arguments": {} }
        }))
        .unwrap();
        let (st_cap_call, _, raw_cap_call) = http_call(
            mcp_addr,
            Method::POST,
            "/mcp",
            &[
                ("Authorization", mcp_auth.as_str()),
                ("Content-Type", "application/json"),
                ("Mcp-Session-Id", session_id.as_str()),
            ],
            Some(Bytes::from(captures_call_body)),
        )
        .await;
        assert_eq!(st_cap_call, StatusCode::OK);
        let cap_rpc: Value = serde_json::from_slice(&raw_cap_call).unwrap();
        assert_ne!(cap_rpc["result"]["isError"], json!(true));
        let cap_text = cap_rpc["result"]["content"][0]["text"]
            .as_str()
            .expect("list_captures text");
        let cap_parsed: Value = serde_json::from_str(cap_text).unwrap();
        let items_len = cap_parsed["items"].as_array().map(|a| a.len()).unwrap_or(0);
        assert!(
            items_len >= 2,
            "expected >= 2 captured items via MCP, got {items_len}"
        );
    });

    // 7. Send SIGTERM and verify clean exit (code 0) with 0 leaked processes
    let pid = child.pid().expect("child pid");
    #[cfg(unix)]
    {
        let kill_status = Command::new("/bin/kill")
            .args(["-s", "TERM", &pid.to_string()])
            .status()
            .expect("send SIGTERM");
        assert!(kill_status.success(), "kill -TERM failed");
    }
    let exit_status = child.wait_with_timeout(Duration::from_secs(10));
    assert!(
        exit_status.success(),
        "expected clean exit after SIGTERM, got {exit_status}"
    );
}

#[test]
fn real_engine_bridge_codec_decode_e2e() {
    let dir = TempDir::new("bridge-codec-e2e");
    let mock_runner = MockCommandRunner::from_sync(|_prog, _args, _env| Ok(CommandOutput::ok("")));
    let opts = AppRuntimeOptions {
        headless: true,
        data_dir: Some(dir.path.clone()),
        proxy_port: Some(0),
        api_port: Some(0),
        mcp_port: Some(0),
        enable_mcp: false,
        acquire_instance_lock: true,
        disable_update_check: true,
        disable_power_monitor: true,
        command_runner: Some(Arc::new(mock_runner)),
    };
    let runtime = AppRuntime::start(opts).expect("start AppRuntime");
    let proxy_addr = runtime.proxy_addr().expect("proxy should be listening");
    let bridge = RealEngineBridge::new(runtime.clone());

    let aes_codec = CodecProfile {
        id: "aes-cbc-e2e".into(),
        name: "AES-CBC E2E".into(),
        enabled: true,
        pattern: "http://*/cipher-cbc*".into(),
        bundle_id: None,
        kind: "aes-cbc".into(),
        compression: "gzip".into(),
        key_format: "base64".into(),
        decode_source: None,
        encode_source: None,
        allow_editing: true,
    };
    let custom_js_codec = CodecProfile {
        id: "custom-js-e2e".into(),
        name: "Custom JS E2E".into(),
        enabled: true,
        pattern: "http://*/custom-js*".into(),
        bundle_id: None,
        kind: "custom-js".into(),
        compression: "none".into(),
        key_format: "base64".into(),
        decode_source: Some("(body) => body.split('').reverse().join('')".into()),
        encode_source: None,
        allow_editing: true,
    };
    bridge
        .save_codecs(vec![aes_codec.clone(), custom_js_codec])
        .expect("save codecs");

    let raw_key = [b'k'; 16];
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(raw_key);
    let plaintext = r#"{"secret":"bridge-decode-ok","n":42}"#;
    let ciphertext =
        streamglass_core::transform(&aes_codec, plaintext, Some(&raw_key), true).expect("encrypt");

    let client_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build client tokio runtime");

    let cipher_for_srv = ciphertext.clone();
    let upstream_addr = client_rt.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind upstream");
        let addr = listener.local_addr().expect("upstream local_addr");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cipher_body = cipher_for_srv.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let cipher_body = cipher_body.clone();
                        async move {
                            let body = match req.uri().path() {
                                "/cipher-cbc" => cipher_body,
                                "/custom-js" => "dlrow-olleh".to_string(),
                                _ => "not found".to_string(),
                            };
                            Ok::<_, std::io::Error>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("Content-Type", "text/plain")
                                    .body(full_body(body))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = server_auto::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        addr
    });

    // 1. Capture keyed AES-CBC response and verify decode_record requires the session key first.
    let (status, _) = client_rt.block_on(send_via_proxy(
        proxy_addr,
        &format!("http://{upstream_addr}/cipher-cbc"),
    ));
    assert_eq!(status, StatusCode::OK);

    let cbc_record_id = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snap = bridge.snapshot().expect("snapshot");
            if let Some(row) = snap
                .records
                .iter()
                .find(|r| r.url.contains("/cipher-cbc") && r.state == "complete")
            {
                break row.id.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for /cipher-cbc"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    assert!(matches!(
        bridge.decode_record(&cbc_record_id, Some("aes-cbc-e2e")),
        Err(BridgeError::Validation(_))
    ));
    assert!(matches!(
        bridge.decode_record("missing-record-id", None),
        Err(BridgeError::NotFound(_))
    ));

    bridge
        .set_codec_key("aes-cbc-e2e".into(), key_b64)
        .expect("set session codec key");

    let decoded_raw = bridge
        .decode_record(&cbc_record_id, Some("aes-cbc-e2e"))
        .expect("decode_record with session key");
    let decoded = parse_codec_decode(decoded_raw.clone()).expect("parse decode_record payload");
    assert_eq!(decoded.codec_id, "aes-cbc-e2e");
    assert_eq!(decoded.body, plaintext);
    assert!(decoded.editable);
    assert!(!decoded.warning.is_empty());
    assert_eq!(
        decoded_raw.get("codecId").and_then(Value::as_str),
        Some("aes-cbc-e2e")
    );

    // 2. Capture custom-js response and verify decode_record executes via live ScriptSandbox.
    let (status_js, _) = client_rt.block_on(send_via_proxy(
        proxy_addr,
        &format!("http://{upstream_addr}/custom-js"),
    ));
    assert_eq!(status_js, StatusCode::OK);

    let js_record_id = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snap = bridge.snapshot().expect("snapshot");
            if let Some(row) = snap
                .records
                .iter()
                .find(|r| r.url.contains("/custom-js") && r.state == "complete")
            {
                break row.id.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for /custom-js"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let js_decoded_raw = bridge
        .decode_record(&js_record_id, Some("custom-js-e2e"))
        .expect("decode_record custom-js");
    let js_decoded = parse_codec_decode(js_decoded_raw).expect("parse custom-js decode payload");
    assert_eq!(js_decoded.codec_id, "custom-js-e2e");
    assert_eq!(js_decoded.body, "hello-world");
    assert!(!js_decoded.editable);

    // 3. Pause a response breakpoint gate, decode via decode_pending_gate, resolve, then check stale gate.
    let rules_rev = bridge.snapshot().expect("snapshot").rules_revision;
    bridge
        .save_rules(
            RuleKind::Breakpoints,
            vec![Rule {
                id: "bp-resp-codec".into(),
                pattern: "http://*/cipher-cbc*".into(),
                method: "GET".into(),
                stages: vec!["response".into()],
                script: None,
                breakpoint: Some(true),
                enabled: Some(true),
                order: None,
                folder_id: None,
                extra: Default::default(),
            }],
            rules_rev,
        )
        .expect("install response breakpoint rule");

    let (tx, rx) = std::sync::mpsc::channel();
    let target_url = format!("http://{upstream_addr}/cipher-cbc");
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build request thread runtime");
        let res = rt.block_on(send_via_proxy(proxy_addr, &target_url));
        let _ = tx.send(res);
    });

    let gate = {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let snap = bridge.snapshot().expect("snapshot");
            if let Some(g) = snap.pending.iter().find(|g| g.stage == "response") {
                break g.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for paused response gate"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };

    let gate_decoded_raw = bridge
        .decode_pending_gate(&gate.token, Some("aes-cbc-e2e"))
        .expect("decode_pending_gate with session key");
    let gate_decoded =
        parse_codec_decode(gate_decoded_raw).expect("parse decode_pending_gate payload");
    assert_eq!(gate_decoded.codec_id, "aes-cbc-e2e");
    assert_eq!(gate_decoded.body, plaintext);
    assert!(gate_decoded.editable);

    bridge
        .resolve_gate(
            gate.token.clone(),
            GateResolution::Continue {
                value: None,
                decoded: None,
                mcp: false,
                approval: None,
            },
        )
        .expect("resolve response gate");

    let (paused_status, paused_body) = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("proxied response after resolving gate");
    assert_eq!(paused_status, StatusCode::OK);
    assert_eq!(String::from_utf8_lossy(&paused_body), ciphertext);

    let stale = bridge.decode_pending_gate(&gate.token, None);
    assert!(
        matches!(stale, Err(BridgeError::Conflict(ref msg)) if msg == "Breakpoint is no longer pending"),
        "expected Conflict for stale gate, got {stale:?}"
    );

    runtime.shutdown();
}

/// GET `path` on the phone setup page, the way a phone without any proxy configured does.
async fn get_setup_page(lan_ip: &str, port: u16, path: &str) -> StatusCode {
    let addr: SocketAddr = format!("{lan_ip}:{port}").parse().expect("setup address");
    http_call(addr, Method::GET, path, &[], None).await.0
}

/// The certificate must stay downloadable whether or not the capture proxy is running: a phone
/// opens this page directly, before it has any proxy configured.
#[test]
fn setup_page_serves_certificate_without_the_proxy() {
    const PATHS: [&str; 5] = [
        "/",
        "/cert.pem",
        "/cert.crt",
        "/streamglass.mobileconfig",
        "/proxy.pac",
    ];
    let Some(lan_ip) = streamglass_platform::lan_addresses::list()
        .into_iter()
        .next()
    else {
        eprintln!("skipped: this machine has no LAN address");
        return;
    };
    let client = tokio::runtime::Runtime::new().expect("client runtime");
    let dir = TempDir::new("setup-page");
    // A free port, so the run never touches the default proxy ports.
    let proxy_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("free port")
        .port();
    let start = || {
        let runner = MockCommandRunner::from_sync(|_prog, _args, _env| Ok(CommandOutput::ok("")));
        AppRuntime::start(AppRuntimeOptions {
            headless: true,
            data_dir: Some(dir.path.clone()),
            proxy_port: Some(proxy_port),
            api_port: Some(0),
            mcp_port: Some(0),
            enable_mcp: false,
            acquire_instance_lock: true,
            disable_update_check: true,
            disable_power_monitor: true,
            command_runner: Some(Arc::new(runner)),
        })
        .expect("start AppRuntime")
    };
    let assert_served = |runtime: &AppRuntime, when: &str| {
        let status = runtime.setup_site().status();
        let port = status
            .port
            .unwrap_or_else(|| panic!("{when}: setup page is not running: {}", status.error));
        for path in PATHS {
            let code = client.block_on(get_setup_page(&lan_ip, port, path));
            assert_eq!(code, StatusCode::OK, "{when}: {path}");
        }
    };

    let runtime = start();
    let bridge = RealEngineBridge::new(runtime.clone());
    assert!(
        !runtime.setup_site().status().running,
        "the setup page must stay off while LAN access is off"
    );
    bridge
        .settings_update(SettingsUpdate {
            listen_host: Some("0.0.0.0".into()),
            ..SettingsUpdate::default()
        })
        .expect("enable LAN access");
    assert_served(&runtime, "proxy running");

    bridge
        .settings_update(SettingsUpdate {
            proxy_enabled: Some(false),
            ..SettingsUpdate::default()
        })
        .expect("stop the proxy");
    assert!(!runtime.proxy().is_running());
    assert_served(&runtime, "proxy stopped");
    runtime.shutdown();
    drop(bridge);
    drop(runtime);

    let runtime = start();
    assert!(!runtime.proxy().is_running());
    assert_served(&runtime, "relaunched with the proxy stopped");

    let bridge = RealEngineBridge::new(runtime.clone());
    bridge
        .settings_update(SettingsUpdate {
            listen_host: Some("127.0.0.1".into()),
            ..SettingsUpdate::default()
        })
        .expect("disable LAN access");
    assert!(!runtime.setup_site().status().running);
    runtime.shutdown();
}

/// Quitting clears ordinary captures from disk but never the ones the user pinned or saved.
#[test]
fn quitting_keeps_only_pinned_and_saved_captures() {
    let dir = TempDir::new("quit-captures");
    let runner = MockCommandRunner::from_sync(|_prog, _args, _env| Ok(CommandOutput::ok("")));
    let runtime = AppRuntime::start(AppRuntimeOptions {
        headless: true,
        data_dir: Some(dir.path.clone()),
        proxy_port: Some(0),
        api_port: Some(0),
        mcp_port: Some(0),
        enable_mcp: false,
        acquire_instance_lock: true,
        disable_update_check: true,
        disable_power_monitor: true,
        command_runner: Some(Arc::new(runner)),
    })
    .expect("start AppRuntime");
    {
        let mut state = runtime.state().lock();
        for id in ["ordinary", "pinned", "saved"] {
            state
                .save_record(CaptureRecord {
                    id: id.into(),
                    method: "GET".into(),
                    url: "https://example.com/".into(),
                    state: "complete".into(),
                    pinned: (id == "pinned").then_some(true),
                    ..Default::default()
                })
                .expect("save capture");
        }
        state.set_saved("saved", true).expect("mark as saved");
    }
    RealEngineBridge::new(runtime.clone()).shutdown();
    drop(runtime);

    let reopened = streamglass_core::EngineState::open(&dir.path, 47821, None).expect("reopen");
    let mut left: Vec<&str> = reopened.records.keys().map(String::as_str).collect();
    left.sort_unstable();
    assert_eq!(left, ["pinned", "saved"]);
}
