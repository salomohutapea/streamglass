//! Deep 1-to-1 protocol & behavioral parity integration tests for `streamglass-proxy`.
//!
//! Covers:
//! - HTTP/2 MITM multiplexing, incremental SSE, stream reset isolation, duplicate Host rejection,
//!   and untrusted upstream 502 handling (`test_http2_compat.py` + `DEPENDENCY_PATCH.md`).
//! - All TLS failure & pinning classification cases (`test_tls_failure.py`).
//! - Device identity/attribution routing, delayed attribution, Android 10.0.2.2 alias routing,
//!   and LAN guard parity (`test_device_routing.py` + `test_applications.py`).
//! - Proxy lifecycle, occupied port rollback, active-flow drain guard, wake, pause mid-SSE,
//!   and Map Local gate discard on pause (`test_proxy_lifecycle.py` + `test_pause.py`).
//! - Large-body (>8 MiB) streaming with bounded 64 KiB preview, streamed header breakpoints,
//!   non-truncated >8 MiB uploads, and 413 rejection before upstream (`test_large_body.py`).
//! - Network Conditioner latency/throttling and immediate cancellation on pause (`test_traffic_tools.py`).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty, Full, StreamBody};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto as server_auto;
use parking_lot::Mutex;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use streamglass_core::{
    AppAttributionResolver, AppAttributionResult, ApplicationInfo, BlockRule, CaptureRecord,
    DeviceIdentity, EngineState, GateResolution, MAX_BODY, MAX_PREVIEW, MapLocalRule,
    NetworkConditioner, Rule, SettingsUpdate,
};
use streamglass_proxy::{
    ProxyConfig, ProxyEvent, ProxyRuntime, SharedProxyState, TlsFailureTracker,
    ring_crypto_provider,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-proxy-deep-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn make_proxy_with_config(
    dir: &TempDir,
    extra_roots: Vec<CertificateDer<'static>>,
    resolver: Option<Arc<dyn AppAttributionResolver>>,
    proxy_port: u16,
) -> (ProxyRuntime, SharedProxyState) {
    let mut engine = EngineState::open(&dir.path, 47821, None).expect("open engine state");
    engine.settings.listen_host = "127.0.0.1".to_string();
    engine.settings.proxy_port = proxy_port;
    engine.settings.proxy_enabled = true;
    let state: SharedProxyState = Arc::new(Mutex::new(engine));
    let mut cfg = ProxyConfig::new(dir.path.join("mitmproxy"));
    cfg.extra_upstream_roots = extra_roots;
    cfg.app_resolver = resolver;
    let proxy = ProxyRuntime::with_config(Arc::clone(&state), cfg).expect("create proxy");
    (proxy, state)
}

fn make_proxy(
    dir: &TempDir,
    extra_roots: Vec<CertificateDer<'static>>,
) -> (ProxyRuntime, SharedProxyState) {
    make_proxy_with_config(dir, extra_roots, None, 0)
}

fn boxed_bytes(
    bytes: impl Into<Bytes>,
) -> http_body_util::combinators::BoxBody<Bytes, std::io::Error> {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
}

async fn spawn_http_origin<F, Fut>(handler: F) -> SocketAddr
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<
            Output = Response<http_body_util::combinators::BoxBody<Bytes, std::io::Error>>,
        > + Send
        + 'static,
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
                    .serve_connection_with_upgrades(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    addr
}

struct TestTlsCert {
    ca_cert_der: CertificateDer<'static>,
    ca_cert_pem: String,
    server_cfg: Arc<rustls::ServerConfig>,
}

fn build_test_tls_cert(host: &str, alpn: Vec<Vec<u8>>) -> TestTlsCert {
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Test Upstream CA");
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_cert_pem = ca_cert.pem();
    let ca_cert_der = CertificateDer::from(ca_cert.der().to_vec());

    let issuer = Issuer::from_ca_cert_pem(&ca_cert_pem, ca_key).unwrap();
    let mut leaf_params =
        CertificateParams::new(vec![host.to_string(), "127.0.0.1".to_string()]).unwrap();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, host);
    leaf_params.use_authority_key_identifier_extension = true;
    leaf_params
        .key_usages
        .push(KeyUsagePurpose::DigitalSignature);
    leaf_params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    let leaf_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let mut server_cfg =
        rustls::ServerConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![
                    CertificateDer::from(leaf_cert.der().to_vec()),
                    ca_cert_der.clone(),
                ],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
            )
            .unwrap();
    server_cfg.alpn_protocols = alpn;
    TestTlsCert {
        ca_cert_der,
        ca_cert_pem,
        server_cfg: Arc::new(server_cfg),
    }
}

async fn open_connect_tunnel(proxy_addr: SocketAddr, authority: &str) -> Result<TcpStream, String> {
    let mut stream = TcpStream::connect(proxy_addr)
        .await
        .map_err(|e| e.to_string())?;
    let connect_req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    stream
        .write_all(connect_req.as_bytes())
        .await
        .map_err(|e| e.to_string())?;

    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("EOF during CONNECT".to_string());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]);
            if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
                return Err(format!("CONNECT rejected: {head}"));
            }
            break;
        }
    }
    Ok(stream)
}

fn tls_connector_trusting_pem(pem: &str, alpn: Vec<Vec<u8>>) -> TlsConnector {
    let mut store = RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        store.add(cert.unwrap()).unwrap();
    }
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(store)
        .with_no_client_auth();
    cfg.alpn_protocols = alpn;
    TlsConnector::from(Arc::new(cfg))
}

async fn send_via_http_proxy(
    proxy_addr: SocketAddr,
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: Bytes,
) -> Result<(u16, Vec<(String, String)>, Bytes), String> {
    let stream = TcpStream::connect(proxy_addr)
        .await
        .map_err(|e| e.to_string())?;
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(stream))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder().method(method).uri(url);
    for (k, v) in headers {
        builder = builder.header(k, v);
    }
    let req = builder
        .body(Full::new(body).map_err(|n| match n {}).boxed())
        .map_err(|e| e.to_string())?;
    let resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let hdrs = resp
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|s| (k.as_str().to_string(), s.to_string()))
        })
        .collect();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .map_err(|e| e.to_string())?
        .to_bytes();
    Ok((status, hdrs, bytes))
}

async fn wait_for_gate(
    events_rx: &mut tokio::sync::broadcast::Receiver<ProxyEvent>,
) -> streamglass_core::PendingGate {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), events_rx.recv()).await {
            Ok(Ok(ProxyEvent::GateOpened { gate })) => return gate,
            Ok(Ok(_)) => continue,
            other => panic!("expected GateOpened, got {other:?}"),
        }
    }
}

async fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    pred()
}

// ---------------------------------------------------------------------------
// 1. HTTP/2 MITM multiplexing, incremental SSE, stream reset isolation,
//    duplicate Host rejection, and untrusted upstream 502
// ---------------------------------------------------------------------------

#[tokio::test]
async fn h2_mitm_multiplexing_incremental_sse_and_stream_reset_isolation() {
    let cert = build_test_tls_cert("localhost", vec![b"h2".to_vec()]);
    let acceptor = TlsAcceptor::from(Arc::clone(&cert.server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let h2_port = listener.local_addr().unwrap().port();

    let origin_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let release_events = Arc::new(Notify::new());
    let reset_ready = Arc::new(Notify::new());
    let reset_stream_cancelled = Arc::new(AtomicBool::new(false));

    let paths_c = Arc::clone(&origin_paths);
    let release_c = Arc::clone(&release_events);
    let reset_ready_c = Arc::clone(&reset_ready);
    let reset_cancelled_c = Arc::clone(&reset_stream_cancelled);

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acc = acceptor.clone();
            let paths = Arc::clone(&paths_c);
            let rel = Arc::clone(&release_c);
            let rr = Arc::clone(&reset_ready_c);
            let rc = Arc::clone(&reset_cancelled_c);
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
                let Ok(mut conn) = h2::server::handshake(tls).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    let path = req.uri().path().to_string();
                    paths.lock().push(path.clone());
                    let rel2 = Arc::clone(&rel);
                    let rr2 = Arc::clone(&rr);
                    let rc2 = Arc::clone(&rc);
                    tokio::spawn(async move {
                        if path == "/reset" {
                            // Keep response body open without END_STREAM until client resets stream
                            let resp = Response::builder().status(200).body(()).unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                rr2.notify_one();
                                let _ = std::future::poll_fn(|cx| send.poll_reset(cx)).await;
                                rc2.store(true, Ordering::Release);
                            }
                        } else if path == "/events" {
                            let resp = Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(())
                                .unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                let first = Bytes::from_static(b"data: first\n\n");
                                send.reserve_capacity(first.len());
                                let _ = send.send_data(first, false);
                                rel2.notified().await;
                                let second = Bytes::from_static(b"data: second\n\n");
                                send.reserve_capacity(second.len());
                                let _ = send.send_data(second, true);
                            }
                        } else {
                            let resp = Response::builder()
                                .status(200)
                                .header("content-type", "text/plain")
                                .body(())
                                .unwrap();
                            if let Ok(mut send) = respond.send_response(resp, false) {
                                let body = Bytes::from_static(b"ok");
                                send.reserve_capacity(body.len());
                                let _ = send.send_data(body, true);
                            }
                        }
                    });
                }
            });
        }
    });

    let dir = TempDir::new("h2-mitm");
    let (proxy, _state) = make_proxy(&dir, vec![cert.ca_cert_der.clone()]);
    proxy
        .apply_settings_update(SettingsUpdate {
            tls_domains: Some(vec!["127.0.0.1".to_string()]),
            ..Default::default()
        })
        .await
        .unwrap();
    let proxy_addr = proxy.start().await.unwrap();

    // Open HTTP/2 MITM connection through CONNECT
    let authority = format!("127.0.0.1:{h2_port}");
    let tcp = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let connector = tls_connector_trusting_pem(proxy.public_ca_pem(), vec![b"h2".to_vec()]);
    let tls = connector
        .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));

    let (mut h2_client, h2_conn) = h2::client::handshake(tls).await.unwrap();
    tokio::spawn(async move {
        let _ = h2_conn.await;
    });

    // 1) Normal HTTP/2 request
    let req_ok = Request::builder()
        .method(Method::GET)
        .uri(format!("https://{authority}/ok"))
        .body(())
        .unwrap();
    let (resp_fut_ok, _) = h2_client.send_request(req_ok, true).unwrap();
    let resp_ok = resp_fut_ok.await.unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    let mut body_ok = resp_ok.into_body();
    let mut got_ok = Vec::new();
    while let Some(chunk) = body_ok.data().await {
        let b = chunk.unwrap();
        let _ = body_ok.flow_control().release_capacity(b.len());
        got_ok.extend_from_slice(&b);
    }
    assert_eq!(got_ok, b"ok");

    // 2) Incremental SSE over HTTP/2 before upstream finishes
    let req_sse = Request::builder()
        .method(Method::GET)
        .uri(format!("https://{authority}/events"))
        .body(())
        .unwrap();
    let (resp_fut_sse, _) = h2_client.send_request(req_sse, true).unwrap();
    let resp_sse = resp_fut_sse.await.unwrap();
    assert_eq!(resp_sse.status(), StatusCode::OK);
    let mut body_sse = resp_sse.into_body();
    let mut first_buf = Vec::new();
    while !first_buf
        .windows(b"data: first\n\n".len())
        .any(|w| w == b"data: first\n\n")
    {
        let chunk = tokio::time::timeout(Duration::from_secs(3), body_sse.data())
            .await
            .expect("first SSE event must arrive before second is sent")
            .unwrap()
            .unwrap();
        let _ = body_sse.flow_control().release_capacity(chunk.len());
        first_buf.extend_from_slice(&chunk);
    }
    assert_eq!(first_buf, b"data: first\n\n");
    release_events.notify_one();
    let mut second_buf = Vec::new();
    while let Some(chunk) = body_sse.data().await {
        let b = chunk.unwrap();
        let _ = body_sse.flow_control().release_capacity(b.len());
        second_buf.extend_from_slice(&b);
    }
    assert_eq!(second_buf, b"data: second\n\n");

    // 3) Multiplexed stream reset isolation: start /reset stream, reset it, sibling /ok stream still completes!
    let req_reset = Request::builder()
        .method(Method::GET)
        .uri(format!("https://{authority}/reset"))
        .body(())
        .unwrap();
    let (resp_fut_reset, mut send_reset) = h2_client.send_request(req_reset, true).unwrap();
    tokio::time::timeout(Duration::from_secs(3), reset_ready.notified())
        .await
        .expect("origin received /reset");

    let req_sibling = Request::builder()
        .method(Method::GET)
        .uri(format!("https://{authority}/ok"))
        .body(())
        .unwrap();
    let (resp_fut_sib, _) = h2_client.send_request(req_sibling, true).unwrap();
    send_reset.send_reset(h2::Reason::CANCEL);
    drop(resp_fut_reset);

    let resp_sib = tokio::time::timeout(Duration::from_secs(3), resp_fut_sib)
        .await
        .expect("sibling HTTP/2 stream must not be blocked or torn down by reset")
        .unwrap();
    assert_eq!(resp_sib.status(), StatusCode::OK);
    let mut body_sib = resp_sib.into_body();
    let mut got_sib = Vec::new();
    while let Some(chunk) = body_sib.data().await {
        let b = chunk.unwrap();
        let _ = body_sib.flow_control().release_capacity(b.len());
        got_sib.extend_from_slice(&b);
    }
    assert_eq!(got_sib, b"ok");
    assert_eq!(
        origin_paths.lock().as_slice(),
        &["/ok", "/events", "/reset", "/ok"]
    );

    proxy.stop(None).await;
}

#[tokio::test]
async fn h2_duplicate_host_rejected_before_origin_and_untrusted_upstream_502() {
    let cert = build_test_tls_cert("localhost", vec![b"h2".to_vec()]);
    let acceptor = TlsAcceptor::from(Arc::clone(&cert.server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let h2_port = listener.local_addr().unwrap().port();
    let origin_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let paths_c = Arc::clone(&origin_paths);

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acc = acceptor.clone();
            let paths = Arc::clone(&paths_c);
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let Ok(mut conn) = h2::server::handshake(tls).await else {
                    return;
                };
                while let Some(Ok((req, mut respond))) = conn.accept().await {
                    paths.lock().push(req.uri().path().to_string());
                    let resp = Response::builder().status(200).body(()).unwrap();
                    if let Ok(mut send) = respond.send_response(resp, false) {
                        let _ = send.send_data(Bytes::from_static(b"ok"), true);
                    }
                }
            });
        }
    });

    // Proxy trusts NO upstream CAs (untrusted cert test)
    let dir = TempDir::new("h2-dup-untrusted");
    let (proxy, _state) = make_proxy(&dir, vec![]);
    proxy
        .apply_settings_update(SettingsUpdate {
            tls_domains: Some(vec!["127.0.0.1".to_string()]),
            ..Default::default()
        })
        .await
        .unwrap();
    let proxy_addr = proxy.start().await.unwrap();

    // 1) Duplicate Host header rejected before reaching origin
    let authority = format!("127.0.0.1:{h2_port}");
    let tcp = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let connector = tls_connector_trusting_pem(proxy.public_ca_pem(), vec![b"h2".to_vec()]);
    let tls = connector
        .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp)
        .await
        .unwrap();
    let (mut h2_client, h2_conn) = h2::client::handshake(tls).await.unwrap();
    tokio::spawn(async move {
        let _ = h2_conn.await;
    });

    let dup_req = Request::builder()
        .method(Method::GET)
        .uri(format!("https://{authority}/duplicate"))
        .header("host", "one.example")
        .header("host", "two.example")
        .body(())
        .unwrap();
    let (dup_fut, _) = h2_client.send_request(dup_req, true).unwrap();
    match dup_fut.await {
        Ok(resp) => assert_eq!(resp.status(), StatusCode::BAD_REQUEST),
        Err(_) => {} // protocol-level RST_STREAM / GOAWAY rejection is also valid
    }
    assert!(
        !origin_paths.lock().iter().any(|p| p == "/duplicate"),
        "Duplicate Host must be rejected before reaching origin"
    );

    // 2) Untrusted upstream certificate -> 502 Bad Gateway before origin request
    let tcp2 = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let tls2 = connector
        .connect(ServerName::try_from("127.0.0.1").unwrap(), tcp2)
        .await
        .unwrap();
    let (mut h2_client2, h2_conn2) = h2::client::handshake(tls2).await.unwrap();
    tokio::spawn(async move {
        let _ = h2_conn2.await;
    });
    let untrusted_req = Request::builder()
        .method(Method::GET)
        .uri(format!("https://{authority}/untrusted"))
        .body(())
        .unwrap();
    let (untrusted_fut, _) = h2_client2.send_request(untrusted_req, true).unwrap();
    let resp = untrusted_fut.await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert!(!origin_paths.lock().iter().any(|p| p == "/untrusted"));

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 2. All test_tls_failure.py cases
// ---------------------------------------------------------------------------

#[test]
fn tls_failure_classifier_covers_all_reference_cases() {
    let tracker = TlsFailureTracker::new();

    // 1) Unknown CA on fresh device -> untrusted-ca
    let info1 = tracker.build_failure_info(
        "client",
        "tlsv1 alert unknown ca",
        "10.0.0.5",
        "api.example.test",
        1.0,
    );
    assert_eq!(info1.side, "client");
    assert_eq!(info1.likely_cause, "untrusted-ca");

    // 2) Disconnect during handshake on fresh device -> untrusted-ca
    assert_eq!(
        tracker.classify_failure(
            "client",
            "Client disconnected during the handshake.",
            "10.0.0.6",
            "api.example.test"
        ),
        "untrusted-ca"
    );
    assert_eq!(
        tracker.classify_failure(
            "client",
            "unexpected end of file",
            "10.0.0.7",
            "api.example.test"
        ),
        "untrusted-ca"
    );

    // 3) Disconnect after other successful handshakes on same device -> pinning
    tracker.record_client_success("10.0.0.8");
    assert_eq!(
        tracker.classify_failure(
            "client",
            "Client disconnected during the handshake.",
            "10.0.0.8",
            "api.example.test"
        ),
        "pinning"
    );

    // 4) Repeated failure on working device -> 1st untrusted-ca, 2nd pinning
    tracker.record_client_success("10.0.0.9");
    assert_eq!(
        tracker.classify_failure(
            "client",
            "tlsv1 alert unknown ca",
            "10.0.0.9",
            "pin.example"
        ),
        "untrusted-ca"
    );
    assert_eq!(
        tracker.classify_failure(
            "client",
            "tlsv1 alert unknown ca",
            "10.0.0.9",
            "pin.example"
        ),
        "pinning"
    );

    // 5) Server-side failure and protocol
    let srv = tracker.build_failure_info(
        "server",
        "The remote server does not speak TLS.",
        "10.0.0.9",
        "api.example.test",
        2.0,
    );
    assert_eq!(srv.side, "server");
    assert_eq!(srv.likely_cause, "protocol");
}

#[tokio::test]
async fn tls_failure_end_to_end_tunnel_attach_pinning_protocol_paused_and_close_after_handshake() {
    let cert = build_test_tls_cert("localhost", vec![b"http/1.1".to_vec()]);
    let acceptor = TlsAcceptor::from(Arc::clone(&cert.server_cfg));
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = tls_listener.accept().await {
            let acc = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, std::io::Error>(Response::new(boxed_bytes("ok")))
                });
                let _ = server_auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            });
        }
    });

    // Plain-text TCP origin that does NOT speak TLS
    let non_tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let non_tls_port = non_tls_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = non_tls_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = tcp.read(&mut buf).await;
                let _ = tcp
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
                let _ = tcp.shutdown().await;
            });
        }
    });

    let dir = TempDir::new("tls-failures");
    let (proxy, state) = make_proxy(&dir, vec![cert.ca_cert_der.clone()]);
    proxy
        .apply_settings_update(SettingsUpdate {
            tls_domains: Some(vec!["127.0.0.1".to_string()]),
            ..Default::default()
        })
        .await
        .unwrap();
    let proxy_addr = proxy.start().await.unwrap();

    // 1) Attach to existing tunnel on untrusted-ca
    let authority = format!("127.0.0.1:{tls_port}");
    let untrusted = tls_connector_trusting_pem(&cert.ca_cert_pem, vec![b"http/1.1".to_vec()]);
    let s1 = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    assert!(
        untrusted
            .connect(ServerName::try_from("127.0.0.1").unwrap(), s1)
            .await
            .is_err()
    );
    assert!(
        wait_until(Duration::from_secs(2), || {
            state.lock().records.values().any(|r| r.state == "error")
        })
        .await
    );
    {
        let st = state.lock();
        assert_eq!(st.records.len(), 1, "Must attach to existing tunnel record");
        let rec = st.records.values().next().unwrap();
        let tf = rec.tls_failure.as_ref().unwrap();
        assert_eq!(tf.side, "client");
        assert_eq!(tf.likely_cause, "untrusted-ca");
    }

    // 2) Establish a successful TLS handshake on this device, then drop mid-handshake -> pinning
    let trusted = tls_connector_trusting_pem(proxy.public_ca_pem(), vec![b"http/1.1".to_vec()]);
    let s_ok = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let tls_ok = trusted
        .connect(ServerName::try_from("127.0.0.1").unwrap(), s_ok)
        .await
        .unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(tls_ok))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender
        .send_request(
            Request::builder()
                .uri("/ok")
                .header("Host", &authority)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    drop(sender);

    // Drop immediately after CONNECT 200 (mid-handshake disconnect on working device -> pinning)
    let s_drop = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    drop(s_drop);
    assert!(
        wait_until(Duration::from_secs(2), || {
            state.lock().records.values().any(|r| {
                r.tls_failure
                    .as_ref()
                    .is_some_and(|tf| tf.likely_cause == "pinning")
            })
        })
        .await
    );

    // 3) Close after handshake without sending any HTTP request -> closed-after-handshake
    state.lock().discard_captures().unwrap();
    let s_close_after = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let tls_no_req = trusted
        .connect(ServerName::try_from("127.0.0.1").unwrap(), s_close_after)
        .await
        .unwrap();
    drop(tls_no_req);
    assert!(
        wait_until(Duration::from_secs(2), || {
            state.lock().records.values().any(|r| {
                r.state == "complete"
                    && r.tls_failure
                        .as_ref()
                        .is_some_and(|tf| tf.likely_cause == "closed-after-handshake")
            })
        })
        .await
    );

    // 3b) When a sibling connection on the same (device, host) sends a decrypted HTTPS request,
    // recent/subsequent zero-request closes are treated as H2 coalescing/preconnections, not TLS errors.
    let s_ok2 = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let tls_ok2 = trusted
        .connect(ServerName::try_from("127.0.0.1").unwrap(), s_ok2)
        .await
        .unwrap();
    let (mut sender2, conn2) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(tls_ok2))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn2.await;
    });
    let resp2 = sender2
        .send_request(
            Request::builder()
                .uri("/coalesced")
                .header("Host", &authority)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
    drop(sender2);

    let s_extra = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let tls_extra = trusted
        .connect(ServerName::try_from("127.0.0.1").unwrap(), s_extra)
        .await
        .unwrap();
    drop(tls_extra);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        state.lock().records.values().all(|r| {
            !r.tls_failure
                .as_ref()
                .is_some_and(|tf| tf.likely_cause == "closed-after-handshake")
        }),
        "zero-request sibling connections on a working decrypted host must not raise closed-after-handshake"
    );

    // 4) Server-side protocol failure (upstream does not speak TLS)
    state.lock().discard_captures().unwrap();
    let non_tls_auth = format!("127.0.0.1:{non_tls_port}");
    let s_srv = open_connect_tunnel(proxy_addr, &non_tls_auth)
        .await
        .unwrap();
    let tls_srv = trusted
        .connect(ServerName::try_from("127.0.0.1").unwrap(), s_srv)
        .await
        .unwrap();
    let (mut sender_srv, conn_srv) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(tls_srv))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn_srv.await;
    });
    let srv_resp = sender_srv
        .send_request(
            Request::builder()
                .uri("/non-tls")
                .header("Host", &non_tls_auth)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(srv_resp.status(), StatusCode::BAD_GATEWAY);
    assert!(
        wait_until(Duration::from_secs(2), || {
            state.lock().records.values().any(|r| {
                r.tls_failure
                    .as_ref()
                    .is_some_and(|tf| tf.side == "server" && tf.likely_cause == "protocol")
            })
        })
        .await
    );

    // 5) Paused capture records nothing on TLS failure
    state.lock().discard_captures().unwrap();
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let s_paused = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let _ = untrusted
        .connect(ServerName::try_from("127.0.0.1").unwrap(), s_paused)
        .await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(state.lock().records.is_empty());

    // 6) Close without TLS (opaque CONNECT tunnel) is NOT flagged with tlsFailure
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(false),
            tls_domains: Some(vec![]),
            ..Default::default()
        })
        .await
        .unwrap();
    let s_opaque = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    drop(s_opaque);
    assert!(
        wait_until(Duration::from_secs(2), || {
            state
                .lock()
                .records
                .values()
                .any(|r| r.kind == "tunnel" && r.state == "complete")
        })
        .await
    );
    let opaque_rec = state.lock().records.values().next().unwrap().clone();
    assert!(opaque_rec.tls_failure.is_none());

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 3. All test_device_routing.py & test_applications.py device routing cases
// ---------------------------------------------------------------------------

struct MockAttributionResolver {
    next_result: Mutex<Option<AppAttributionResult>>,
    notify: Mutex<Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>>,
    calls: AtomicUsize,
}

impl MockAttributionResolver {
    fn immediate(res: Option<AppAttributionResult>) -> Arc<Self> {
        Arc::new(Self {
            next_result: Mutex::new(res),
            notify: Mutex::new(None),
            calls: AtomicUsize::new(0),
        })
    }

    fn set_result(&self, res: Option<AppAttributionResult>) {
        *self.next_result.lock() = res;
    }

    fn arm_delay(&self) -> Arc<(std::sync::Mutex<bool>, std::sync::Condvar)> {
        let pair = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        *self.notify.lock() = Some(Arc::clone(&pair));
        pair
    }

    fn clear_delay(&self) {
        *self.notify.lock() = None;
    }
}

impl AppAttributionResolver for MockAttributionResolver {
    fn resolve_client(
        &self,
        _client_host: &str,
        _client_port: u16,
        _proxy_port: u16,
    ) -> Option<AppAttributionResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let pair_opt = self.notify.lock().clone();
        if let Some(pair) = pair_opt {
            let (lock, cvar) = &*pair;
            let mut ready = lock.lock().unwrap();
            while !*ready {
                ready = cvar.wait(ready).unwrap();
            }
        }
        self.next_result.lock().clone()
    }

    fn resolve_icon(&self, _app_id: &str) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn device_routing_android_alias_late_attribution_and_device_identity() {
    let origin = spawn_http_origin(|req| async move {
        let host_hdr = req
            .headers()
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let uri_str = req.uri().to_string();
        if req
            .headers()
            .get("upgrade")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
        {
            return Response::builder()
                .status(StatusCode::SWITCHING_PROTOCOLS)
                .header("upgrade", "websocket")
                .header("connection", "Upgrade")
                .header("x-seen-host", host_hdr)
                .body(boxed_bytes(""))
                .unwrap();
        }
        Response::builder()
            .status(200)
            .body(boxed_bytes(format!("host={host_hdr};uri={uri_str}")))
            .unwrap()
    })
    .await;

    let android_emu = AppAttributionResult {
        client_is_local: Some(true),
        application: Some(ApplicationInfo {
            id: Some("app:42".into()),
            name: Some("SampleApp".into()),
            kind: Some("application".into()),
            pid: Some(42),
            bundle_id: Some("com.example.sampleapp".into()),
            platform: Some("android".into()),
            icon: None,
            extra: Default::default(),
        }),
        device: DeviceIdentity {
            device_id: Some("android-emulator:Example_Phone_API_35".into()),
            device_name: Some("Example Phone API 35".into()),
            device_kind: Some("androidEmulator".into()),
        },
    };
    let ios_sim = AppAttributionResult {
        client_is_local: Some(true),
        application: None,
        device: DeviceIdentity {
            device_id: Some("ios-simulator:00000000-0000-4000-8000-000000000001".into()),
            device_name: Some("iPhone Example (iOS 18.0)".into()),
            device_kind: Some("iosSimulator".into()),
        },
    };

    let resolver = MockAttributionResolver::immediate(Some(android_emu.clone()));
    let dir = TempDir::new("device-routing");
    let (proxy, state) = make_proxy_with_config(
        &dir,
        vec![],
        Some(Arc::clone(&resolver) as Arc<dyn AppAttributionResolver>),
        0,
    );
    let proxy_addr = proxy.start().await.unwrap();

    // 1) Android emulator routes 10.0.2.2:<origin_port> to 127.0.0.1:<origin_port>
    //    over plain HTTP, preserving URL, Host header, and annotating record!
    let alias_url = format!("http://10.0.2.2:{}/status", origin.port());
    let (status, _, body) =
        send_via_http_proxy(proxy_addr, Method::GET, &alias_url, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status, 200);
    let body_str = String::from_utf8_lossy(&body);
    assert!(body_str.contains(&format!("host=10.0.2.2:{}", origin.port())));
    assert!(body_str.contains("/status"));
    {
        let st = state.lock();
        let rec = st.records.values().next().unwrap();
        assert_eq!(rec.url, alias_url);
        assert_eq!(
            rec.device_id.as_deref(),
            Some("android-emulator:Example_Phone_API_35")
        );
        assert_eq!(rec.device_name.as_deref(), Some("Example Phone API 35"));
        assert_eq!(rec.device_kind.as_deref(), Some("androidEmulator"));
        assert_eq!(rec.device_platform(), Some("android"));
        assert!(
            rec.annotation
                .as_ref()
                .is_some_and(|a| a.note.contains("Routed to this Mac"))
        );
    }

    // 2) Opaque CONNECT + WebSocket upgrade over 10.0.2.2 also route to 127.0.0.1
    let tunnel = open_connect_tunnel(proxy_addr, &format!("10.0.2.2:{}", origin.port()))
        .await
        .unwrap();
    drop(tunnel);
    assert!(
        wait_until(Duration::from_secs(2), || {
            state.lock().records.values().any(|r| {
                r.kind == "tunnel"
                    && r.annotation
                        .as_ref()
                        .is_some_and(|a| a.note.contains("Routed to this Mac"))
            })
        })
        .await
    );

    let (ws_status, ws_hdrs, _) = send_via_http_proxy(
        proxy_addr,
        Method::GET,
        &alias_url,
        vec![("Connection", "Upgrade"), ("Upgrade", "websocket")],
        Bytes::new(),
    )
    .await
    .unwrap();
    assert_eq!(ws_status, 101);
    assert!(ws_hdrs.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("upgrade")
    }));
    assert!(
        ws_hdrs
            .iter()
            .any(|(k, v)| k == "x-seen-host" && v == &format!("10.0.2.2:{}", origin.port()))
    );

    // 3) Paused capture with androidEmulator still routes 10.0.2.2 -> 127.0.0.1 and records nothing!
    state.lock().discard_captures().unwrap();
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let (p_status, _, p_body) =
        send_via_http_proxy(proxy_addr, Method::GET, &alias_url, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(p_status, 200);
    assert!(String::from_utf8_lossy(&p_body).contains("/status"));
    assert!(state.lock().records.is_empty());

    // 4) Delayed attribution: request completes & client disconnects BEFORE lookup finishes,
    //    then lookup finishes and updates both in-memory & SQLite records!
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    resolver.set_result(Some(ios_sim.clone()));
    let delay_pair = resolver.arm_delay();

    let real_url = format!("http://127.0.0.1:{}/late-attrib", origin.port());
    let (late_status, _, _) = send_via_http_proxy(
        proxy_addr,
        Method::GET,
        &real_url,
        vec![(
            "User-Agent",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
        )],
        Bytes::new(),
    )
    .await
    .unwrap();
    assert_eq!(late_status, 200);
    // Before lookup answers: deviceId is None and platform falls back to User-Agent ("mac")
    let rec_id = {
        let st = state.lock();
        let rec = st.records.values().next().unwrap();
        assert_eq!(rec.state, "complete");
        assert!(rec.device_id.is_none());
        assert_eq!(rec.device_platform(), Some("mac"));
        rec.id.clone()
    };

    // Release delayed lookup AFTER request completed and connection closed!
    {
        let (lock, cvar) = &*delay_pair;
        let mut ready = lock.lock().unwrap();
        *ready = true;
        cvar.notify_all();
    }
    resolver.clear_delay();

    assert!(
        wait_until(Duration::from_secs(2), || {
            state
                .lock()
                .records
                .get(&rec_id)
                .is_some_and(|r| r.device_id.as_deref() == ios_sim.device.device_id.as_deref())
        })
        .await
    );
    {
        let mut st = state.lock();
        let rec = st.records.get(&rec_id).unwrap();
        assert_eq!(
            rec.device_id.as_deref(),
            Some("ios-simulator:00000000-0000-4000-8000-000000000001")
        );
        assert_eq!(
            rec.device_name.as_deref(),
            Some("iPhone Example (iOS 18.0)")
        );
        assert_eq!(rec.device_kind.as_deref(), Some("iosSimulator"));
        assert_eq!(rec.device_platform(), Some("ios"));
        assert_eq!(
            rec.effective_device(),
            "ios-simulator:00000000-0000-4000-8000-000000000001"
        );
        // Persisted in SQLite too!
        let persisted = st.storage.load_live_captures().unwrap();
        let disk_rec = persisted
            .records
            .into_iter()
            .find(|r| r.id == rec_id)
            .unwrap();
        assert_eq!(
            disk_rec.device_id.as_deref(),
            Some("ios-simulator:00000000-0000-4000-8000-000000000001")
        );
    }

    // 5) Device deletion scopes by deviceId (loopback records sharing 127.0.0.1 stay isolated)
    let mac_rec = CaptureRecord {
        id: "mac-rec".into(),
        url: real_url.clone(),
        method: "GET".into(),
        device: "127.0.0.1".into(),
        started_at: 1.0,
        state: "complete".into(),
        ..Default::default()
    };
    let mut emu_rec = mac_rec.clone();
    emu_rec.id = "emu-rec".into();
    emu_rec.started_at = 2.0;
    emu_rec.device_id = android_emu.device.device_id.clone();
    emu_rec.device_kind = android_emu.device.device_kind.clone();
    {
        let mut st = state.lock();
        st.save_record(mac_rec).unwrap();
        st.save_record(emu_rec).unwrap();
        let deleted_sim = st
            .delete_records(None, ios_sim.device.device_id.as_deref())
            .unwrap();
        assert_eq!(deleted_sim, 1);
        assert!(st.records.contains_key("mac-rec"));
        assert!(st.records.contains_key("emu-rec"));
        let deleted_mac = st.delete_records(None, Some("127.0.0.1")).unwrap();
        assert_eq!(deleted_mac, 1);
        assert!(!st.records.contains_key("mac-rec"));
        assert!(st.records.contains_key("emu-rec"));
    }

    // 6) LAN Guard policy unit + flow checks matching test_device_routing.py
    {
        let mut st = state.lock();
        let mgmt_port = st.management_port;
        let mut settings = st.settings.clone();
        settings.proxy_port = 9090;
        let check_unapproved = st
            .lan_guard
            .client_connected(&mut settings, "192.168.1.30", 100.0);
        assert!(!check_unapproved.allowed);
        st.lan_guard
            .decide(&mut settings, "192.168.1.30", true, 100.0)
            .unwrap();

        // LAN client cannot reach 10.0.2.2 (private IP, never rewritten for LAN clients)
        let err_alias = st.lan_guard.check_flow(
            &mut settings,
            mgmt_port,
            "192.168.1.30",
            "10.0.2.2",
            &["10.0.2.2".parse().unwrap()],
            8081,
            101.0,
        );
        assert!(err_alias.is_err());

        // LAN client reaching 127.0.0.1:5000 requires explicit destination approval
        let err_5000 = st.lan_guard.check_flow(
            &mut settings,
            mgmt_port,
            "192.168.1.30",
            "127.0.0.1",
            &["127.0.0.1".parse().unwrap()],
            5000,
            101.0,
        );
        assert!(err_5000.unwrap_err().contains("approve this Mac"));

        // Even with approval, non-dev-server ports (22, mgmt, proxyPort) are always denied
        settings.lan_allowed_destinations =
            vec!["localhost".into(), "127.0.0.0/8".into(), "::1".into()];
        assert!(
            st.lan_guard
                .check_flow(
                    &mut settings,
                    mgmt_port,
                    "192.168.1.30",
                    "127.0.0.1",
                    &["127.0.0.1".parse().unwrap()],
                    5000,
                    102.0,
                )
                .is_ok()
        );
        for blocked_port in [22, mgmt_port, settings.proxy_port] {
            let res = st.lan_guard.check_flow(
                &mut settings,
                mgmt_port,
                "192.168.1.30",
                "localhost",
                &["127.0.0.1".parse().unwrap()],
                blocked_port,
                102.0,
            );
            assert!(res.unwrap_err().contains("dev-server ports"));
        }

        // DNS rebinding check after connect
        let rebind = st.lan_guard.check_connected_peer(
            &settings,
            mgmt_port,
            "192.168.1.30",
            "public.example.test",
            "127.0.0.1".parse().unwrap(),
            22,
        );
        assert!(rebind.unwrap().contains("dev-server ports"));
    }

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 4. All test_proxy_lifecycle.py + test_pause.py cases
// ---------------------------------------------------------------------------

#[tokio::test]
async fn proxy_lifecycle_ports_occupied_wake_drain_pause_sse_and_map_local_discard() {
    // 1) Startup on occupied port reports error and recovers after port change
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_port = occupied.local_addr().unwrap().port();
    let dir = TempDir::new("lifecycle");
    let (proxy, state) = make_proxy_with_config(&dir, vec![], None, occupied_port);
    let err = proxy.start().await.unwrap_err();
    assert!(err.to_string().contains(&occupied_port.to_string()));
    {
        let st = state.lock();
        assert!(!st.proxy_running);
        assert!(st.proxy_error.contains("Proxyman"));
    }
    let port1 = free_port();
    state.lock().settings.proxy_port = port1;
    let bound = proxy.start().await.unwrap();
    assert_eq!(bound.port(), port1);
    assert!(state.lock().proxy_running);
    assert_eq!(state.lock().proxy_error, "");

    // 2) Stop releases listener and play restarts on same port (2 cycles)
    for _ in 0..2 {
        let out_stop = proxy
            .apply_settings_update(SettingsUpdate {
                proxy_enabled: Some(false),
                capture_paused: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(!out_stop.settings.proxy_enabled);
        assert!(!proxy.is_running());
        assert!(TcpStream::connect(("127.0.0.1", port1)).await.is_err());

        let out_play = proxy
            .apply_settings_update(SettingsUpdate {
                proxy_enabled: Some(true),
                capture_paused: Some(false),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(out_play.settings.proxy_enabled);
        assert!(!out_play.settings.capture_paused);
        assert!(proxy.is_running());
        let s = TcpStream::connect(("127.0.0.1", port1)).await.unwrap();
        drop(s);
    }

    // 3) Occupied port on apply_settings_update restores previous listener without exiting
    let rollback_err = proxy
        .apply_settings_update(SettingsUpdate {
            proxy_port: Some(occupied_port),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        rollback_err
            .to_string()
            .contains("previous settings restored")
    );
    assert_eq!(state.lock().settings.proxy_port, port1);
    assert!(proxy.is_running());
    let s_prev = TcpStream::connect(("127.0.0.1", port1)).await.unwrap();
    drop(s_prev);
    drop(occupied);

    // 4) Wake closes idle client connections and keeps listener; leaves stopped proxy stopped
    let mut idle_conn = TcpStream::connect(("127.0.0.1", port1)).await.unwrap();
    idle_conn
        .write_all(b"GET http://example.invalid/ HTTP/1.1\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let wake1 = proxy.wake().await.unwrap();
    assert!(!wake1.restarted_listener);
    assert!(wake1.closed_connections >= 1);
    let mut eof_buf = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), idle_conn.read(&mut eof_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(n, 0, "idle connection should see EOF after wake");
    let s_alive = TcpStream::connect(("127.0.0.1", port1)).await.unwrap();
    drop(s_alive);

    // Wake leaves a stopped proxy stopped
    proxy
        .apply_settings_update(SettingsUpdate {
            proxy_enabled: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    let wake_stopped = proxy.wake().await.unwrap();
    assert_eq!(wake_stopped.closed_connections, 0);
    assert!(!wake_stopped.restarted_listener);
    assert!(!proxy.is_running());

    // Restart proxy for SSE & Map Local tests
    let port2 = free_port();
    proxy
        .apply_settings_update(SettingsUpdate {
            proxy_enabled: Some(true),
            proxy_port: Some(port2),
            ..Default::default()
        })
        .await
        .unwrap();
    let proxy_addr = proxy.listen_addr().unwrap();

    // 5) Pause during active SSE stream flushes partial frame and does not re-engage on resume;
    //    also verifies listener port change is blocked while active SSE stream is open!
    let sse_step = Arc::new(Notify::new());
    let sse_step_c = Arc::clone(&sse_step);
    let origin_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&origin_hits);
    let origin = spawn_http_origin(move |req| {
        let step = Arc::clone(&sse_step_c);
        let hits = Arc::clone(&hits_c);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let path = req.uri().path().to_string();
            if path == "/sse-pause" {
                let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
                tokio::spawn(async move {
                    let _ = tx
                        .send(Ok(Frame::data(Bytes::from_static(b"data: par"))))
                        .await;
                    step.notified().await;
                    let _ = tx
                        .send(Ok(Frame::data(Bytes::from_static(
                            b"tial\r\n\r\n: raw\r\n\r\n",
                        ))))
                        .await;
                    step.notified().await;
                    let _ = tx
                        .send(Ok(Frame::data(Bytes::from_static(
                            b"data: remains raw\n\n",
                        ))))
                        .await;
                });
                let stream = futures_util::stream::unfold(rx, |mut r| async move {
                    r.recv().await.map(|item| (item, r))
                });
                return Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(http_body_util::combinators::BoxBody::new(StreamBody::new(
                        stream,
                    )))
                    .unwrap();
            }
            Response::builder()
                .status(200)
                .body(boxed_bytes("origin-fallback"))
                .unwrap()
        }
    })
    .await;

    let sse_tcp = TcpStream::connect(proxy_addr).await.unwrap();
    let (mut sse_sender, sse_conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(sse_tcp))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = sse_conn.await;
    });
    let sse_url = format!("http://127.0.0.1:{}/sse-pause", origin.port());
    let sse_resp = sse_sender
        .send_request(
            Request::builder()
                .uri(&sse_url)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), 200);
    let mut sse_body = sse_resp.into_body();

    // Active streaming flow must block listener port change
    assert!(proxy.has_active_flows());
    let port_change_err = proxy
        .apply_settings_update(SettingsUpdate {
            proxy_port: Some(free_port()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(port_change_err.to_string().contains("active flows"));

    // Give parser time to buffer `b"data: par"`
    tokio::time::sleep(Duration::from_millis(50)).await;
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    // Buffered partial frame flushes immediately on pause!
    let mut collected_sse = Vec::new();
    let f1 = tokio::time::timeout(
        Duration::from_secs(2),
        std::future::poll_fn(|cx| Pin::new(&mut sse_body).poll_frame(cx)),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap()
    .into_data()
    .unwrap();
    collected_sse.extend_from_slice(&f1);
    assert_eq!(collected_sse, b"data: par");

    // Resume capture -> remaining SSE stream stays raw passthrough!
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    sse_step.notify_one();
    tokio::time::sleep(Duration::from_millis(30)).await;
    sse_step.notify_one();

    let rest_sse = sse_body.collect().await.unwrap().to_bytes();
    collected_sse.extend_from_slice(&rest_sse);
    assert_eq!(
        collected_sse,
        b"data: partial\r\n\r\n: raw\r\n\r\ndata: remains raw\n\n"
    );
    drop(sse_sender);

    // 6) Map Local gate discarded on pause -> even if immediately resumed, fetches real origin!
    {
        let mut st = state.lock();
        st.rules = vec![Rule {
            id: "bp-resp".into(),
            pattern: "*".into(),
            method: "*".into(),
            stages: vec!["response".into()],
            script: None,
            breakpoint: Some(true),
            enabled: Some(true),
            order: None,
            folder_id: None,
            extra: Default::default(),
        }];
        st.traffic_tools.map_local_rules = vec![MapLocalRule {
            id: "ml-1".into(),
            name: "Local Fixture".into(),
            enabled: true,
            method: "GET".into(),
            pattern: "*/local-item".into(),
            status_code: 299,
            headers: vec![],
            body_base64: base64::engine::general_purpose::STANDARD.encode(b"local-body"),
            file_name: None,
            event_delays_ms: None,
        }];
        st.changed(None);
    }
    let mut events_rx = proxy.subscribe();
    let item_url = format!("http://127.0.0.1:{}/local-item", origin.port());
    let item_url_c = item_url.clone();
    let req_task = tokio::spawn(async move {
        send_via_http_proxy(proxy_addr, Method::GET, &item_url_c, vec![], Bytes::new()).await
    });
    let gate = wait_for_gate(&mut events_rx).await;
    assert_eq!(gate.value["statusCode"], 299);

    // Wake while gated MUST keep the gated connection open
    let wake_gated = proxy.wake().await.unwrap();
    assert_eq!(wake_gated.closed_connections, 0);

    // Pause then immediately resume -> Map Local must still be discarded and real origin fetched
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    let (status_ml, _, body_ml) = req_task.await.unwrap().unwrap();
    assert_eq!(status_ml, 200);
    assert_eq!(body_ml.as_ref(), b"origin-fallback");

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 5. Large-body (>8 MiB) streaming, preview, streamed header breakpoint,
//    non-truncated >8 MiB upload, and 413 rejection before upstream
// ---------------------------------------------------------------------------

#[tokio::test]
async fn large_body_streaming_preview_breakpoint_and_oversized_upload_413() {
    let chunk: Vec<u8> = (0..=255u8).cycle().take(64 * 1024).collect();
    let chunk_count = 160usize; // 160 * 64 KiB = 10 MiB (> 8 MiB MAX_BODY)
    let expected_total = chunk.len() * chunk_count;
    let mut expected_bytes = Vec::with_capacity(expected_total);
    for _ in 0..chunk_count {
        expected_bytes.extend_from_slice(&chunk);
    }

    let origin_hits = Arc::new(AtomicUsize::new(0));
    let last_upload_len = Arc::new(AtomicUsize::new(0));
    let origin_continue = Arc::new(Notify::new());
    let late_pause_flag = Arc::new(AtomicBool::new(false));

    let hits_c = Arc::clone(&origin_hits);
    let upload_c = Arc::clone(&last_upload_len);
    let cont_c = Arc::clone(&origin_continue);
    let late_c = Arc::clone(&late_pause_flag);
    let chunk_c = chunk.clone();

    let origin = spawn_http_origin(move |req| {
        let hits = Arc::clone(&hits_c);
        let up = Arc::clone(&upload_c);
        let cont = Arc::clone(&cont_c);
        let late_flag = Arc::clone(&late_c);
        let ch = chunk_c.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let path = req.uri().path().to_string();
            let query = req.uri().query().unwrap_or("").to_string();
            if path == "/upload" {
                let collected = req.into_body().collect().await.unwrap().to_bytes();
                up.store(collected.len(), Ordering::SeqCst);
                return Response::builder()
                    .status(200)
                    .body(boxed_bytes(format!("uploaded:{}", collected.len())))
                    .unwrap();
            }

            let is_length = path.ends_with("/length");
            let is_late = query.contains("late=1") || late_flag.load(Ordering::Acquire);
            let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(16);
            tokio::spawn(async move {
                let data_chunk = Bytes::from(ch);
                for idx in 0..chunk_count {
                    if tx.send(Ok(Frame::data(data_chunk.clone()))).await.is_err() {
                        break;
                    }
                    if is_late && idx == 128 {
                        cont.notified().await;
                    }
                }
            });
            let stream = futures_util::stream::unfold(rx, |mut r| async move {
                r.recv().await.map(|item| (item, r))
            });
            let mut builder = Response::builder()
                .status(200)
                .header("content-type", "application/octet-stream");
            if is_length {
                builder = builder.header("content-length", expected_total.to_string());
            }
            builder
                .body(http_body_util::combinators::BoxBody::new(StreamBody::new(
                    stream,
                )))
                .unwrap()
        }
    })
    .await;

    let dir = TempDir::new("large-body");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    // 1) Content-Length 10 MiB and chunked 10 MiB both forward 100% intact, spill to disk with
    //    64 KiB preview, and lazy-load the full body via `load_full_body`.
    for framing in ["length", "chunked"] {
        state.lock().discard_captures().unwrap();
        let url = format!("http://127.0.0.1:{}/large/{framing}", origin.port());
        let (status, _, body) =
            send_via_http_proxy(proxy_addr, Method::GET, &url, vec![], Bytes::new())
                .await
                .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body.len(), expected_total);
        assert_eq!(body.as_ref(), expected_bytes.as_slice());

        assert!(
            wait_until(Duration::from_secs(2), || {
                state.lock().records.values().any(|r| r.state == "complete")
            })
            .await
        );
        let st = state.lock();
        let rec = st.records.values().next().unwrap();
        assert_eq!(rec.capture_warning, None);
        let resp_msg = rec.response.as_ref().unwrap();
        assert_eq!(resp_msg.body_unavailable, None);
        assert_eq!(resp_msg.body_stored, Some(true));
        assert!(resp_msg.body_file.is_some());
        assert_eq!(resp_msg.body_bytes, Some(expected_total as u64));
        assert_eq!(resp_msg.body_preview_bytes, Some(MAX_PREVIEW as u64));
        assert_eq!(resp_msg.body, "");
        assert_eq!(resp_msg.body_base64, "");
        let loaded = st
            .load_full_body(&rec.id, streamglass_core::BodySide::Response)
            .expect("load spilled response body");
        assert_eq!(loaded.as_ref(), expected_bytes.as_slice());
    }

    // 2) Unknown-length >8 MiB response breakpoint edits headers before emission, rejects body edit
    {
        let mut st = state.lock();
        st.rules = vec![Rule {
            id: "large-hdr-bp".into(),
            pattern: "*/large/*".into(),
            method: "*".into(),
            stages: vec!["response".into()],
            script: None,
            breakpoint: Some(true),
            enabled: Some(true),
            order: None,
            folder_id: None,
            extra: Default::default(),
        }];
        st.changed(None);
    }
    let mut events_rx = proxy.subscribe();
    let late_url = format!("http://127.0.0.1:{}/large/chunked?late=1", origin.port());
    let req_task = tokio::spawn(async move {
        send_via_http_proxy(proxy_addr, Method::GET, &late_url, vec![], Bytes::new()).await
    });

    let gate = wait_for_gate(&mut events_rx).await;
    assert_eq!(gate.value["bodyUnavailable"], true);

    // Body edit on streamed response must be rejected
    let mut bad_edit = gate.value.clone();
    bad_edit["body"] = serde_json::json!("replacement");
    let reject_res = proxy.resolve_gate(
        &gate.token,
        GateResolution::Continue {
            value: Some(bad_edit),
            decoded: None,
            mcp: false,
            approval: None,
        },
    );
    assert!(reject_res.is_err());

    // Header + status edit succeeds before emission
    let mut good_edit = gate.value.clone();
    good_edit["statusCode"] = serde_json::json!(202);
    if let Some(arr) = good_edit["headers"].as_array_mut() {
        arr.push(serde_json::json!(["X-Edited", "yes"]));
    }
    proxy
        .resolve_gate(
            &gate.token,
            GateResolution::Continue {
                value: Some(good_edit),
                decoded: None,
                mcp: false,
                approval: None,
            },
        )
        .unwrap();
    origin_continue.notify_one();

    let (status_bp, hdrs_bp, body_bp) = req_task.await.unwrap().unwrap();
    assert_eq!(status_bp, 202);
    assert!(hdrs_bp.iter().any(|(k, v)| k == "x-edited" && v == "yes"));
    assert_eq!(body_bp.len(), expected_total);
    assert_eq!(body_bp.as_ref(), expected_bytes.as_slice());

    // 3) 204 status edit on >8 MiB response strips framing and discards body cleanly
    let len_url = format!("http://127.0.0.1:{}/large/length", origin.port());
    let req_204 = tokio::spawn(async move {
        send_via_http_proxy(proxy_addr, Method::GET, &len_url, vec![], Bytes::new()).await
    });
    let gate_204 = wait_for_gate(&mut events_rx).await;
    let mut edit_204 = gate_204.value.clone();
    edit_204["statusCode"] = serde_json::json!(204);
    proxy
        .resolve_gate(
            &gate_204.token,
            GateResolution::Continue {
                value: Some(edit_204),
                decoded: None,
                mcp: false,
                approval: None,
            },
        )
        .unwrap();
    let (status_204, hdrs_204, body_204) = req_204.await.unwrap().unwrap();
    assert_eq!(status_204, 204);
    assert!(!hdrs_204.iter().any(|(k, _)| k == "content-length"));
    assert!(body_204.is_empty());

    // 4) Non-413 >8 MiB upload without Map Local/Block forwards 100% intact (not truncated!)
    {
        let mut st = state.lock();
        st.rules.clear();
        st.discard_captures().unwrap();
        st.changed(None);
    }
    let big_upload = Bytes::from(vec![b'U'; MAX_BODY + 1024 * 1024]); // 9 MiB
    let upload_url = format!("http://127.0.0.1:{}/upload", origin.port());
    let (up_status, _, up_body) = send_via_http_proxy(
        proxy_addr,
        Method::POST,
        &upload_url,
        vec![],
        big_upload.clone(),
    )
    .await
    .unwrap();
    assert_eq!(up_status, 200);
    assert_eq!(
        up_body.as_ref(),
        format!("uploaded:{}", big_upload.len()).as_bytes()
    );
    assert_eq!(last_upload_len.load(Ordering::SeqCst), big_upload.len());

    // 5) Oversized upload (>8 MiB) rejected with 413 BEFORE reaching upstream on Block & Map Local
    let hits_before_413 = origin_hits.load(Ordering::SeqCst);
    {
        let mut st = state.lock();
        st.traffic_tools.block_rules = vec![BlockRule {
            id: "blk-up".into(),
            name: "Block Upload".into(),
            enabled: true,
            method: "POST".into(),
            pattern: "*/upload".into(),
            group: None,
            action: "respond".into(),
            status_code: 403,
            body: Some("blocked".into()),
        }];
        st.changed(None);
    }
    // 5a) Known Content-Length > 8 MiB
    let (s413_len, _, b413_len) = send_via_http_proxy(
        proxy_addr,
        Method::POST,
        &upload_url,
        vec![],
        big_upload.clone(),
    )
    .await
    .unwrap();
    assert_eq!(s413_len, 413);
    assert!(String::from_utf8_lossy(&b413_len).contains("no upstream request was sent"));
    assert_eq!(origin_hits.load(Ordering::SeqCst), hits_before_413);

    // 5b) Unknown-length chunked upload > 8 MiB with Map Local active
    {
        let mut st = state.lock();
        st.traffic_tools.block_rules.clear();
        st.traffic_tools.map_local_rules = vec![MapLocalRule {
            id: "ml-up".into(),
            name: "Local Upload".into(),
            enabled: true,
            method: "POST".into(),
            pattern: "*/upload".into(),
            status_code: 201,
            headers: vec![],
            body_base64: base64::engine::general_purpose::STANDARD.encode(b"ok"),
            file_name: None,
            event_delays_ms: None,
        }];
        st.changed(None);
    }
    let tcp_chunked = TcpStream::connect(proxy_addr).await.unwrap();
    let (mut sender_c, conn_c) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(tcp_chunked))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn_c.await;
    });
    let (up_tx, up_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
    let big_c = big_upload.clone();
    tokio::spawn(async move {
        for part in big_c.chunks(512 * 1024) {
            if up_tx
                .send(Ok(Frame::data(Bytes::copy_from_slice(part))))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let stream_up = futures_util::stream::unfold(up_rx, |mut r| async move {
        r.recv().await.map(|item| (item, r))
    });
    let req_chunked = Request::builder()
        .method(Method::POST)
        .uri(&upload_url)
        .body(http_body_util::combinators::BoxBody::new(StreamBody::new(
            stream_up,
        )))
        .unwrap();
    let resp_chunked = sender_c.send_request(req_chunked).await.unwrap();
    assert_eq!(resp_chunked.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(origin_hits.load(Ordering::SeqCst), hits_before_413);

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 6. Network Conditioner latency & bandwidth throttling + immediate cancellation on pause
// ---------------------------------------------------------------------------

#[tokio::test]
async fn network_conditioner_delay_throttle_and_immediate_pause_cancel() {
    let payload = vec![b'N'; 16_000];
    let payload_c = payload.clone();
    let origin = spawn_http_origin(move |req| {
        let p = payload_c.clone();
        async move {
            let body = req.into_body().collect().await.unwrap().to_bytes();
            let resp_bytes = if body.is_empty() {
                Bytes::from(p)
            } else {
                body
            };
            Response::builder()
                .status(200)
                .body(boxed_bytes(resp_bytes))
                .unwrap()
        }
    })
    .await;

    let dir = TempDir::new("network-cond");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    // 1) Latency delayMs applies when active
    {
        let mut st = state.lock();
        st.traffic_tools.network = NetworkConditioner {
            enabled: true,
            delay_ms: 150,
            download_kbps: 0,
            upload_kbps: 0,
            host_pattern: "*".into(),
            device_id: String::new(),
        };
        st.changed(None);
    }
    let url = format!("http://127.0.0.1:{}/net", origin.port());
    let t0 = Instant::now();
    let (status1, _, body1) =
        send_via_http_proxy(proxy_addr, Method::GET, &url, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status1, 200);
    assert_eq!(body1.len(), payload.len());
    assert!(
        t0.elapsed() >= Duration::from_millis(120),
        "expected delayMs >= 120ms, got {:?}",
        t0.elapsed()
    );

    // 2) Long delayMs (5000ms) + slow downloadKbps (1 kbps -> >120s) is cancelled immediately on pause!
    {
        let mut st = state.lock();
        st.traffic_tools.network = NetworkConditioner {
            enabled: true,
            delay_ms: 5000,
            download_kbps: 1,
            upload_kbps: 1,
            host_pattern: "*".into(),
            device_id: String::new(),
        };
        st.changed(None);
    }
    let url_c = url.clone();
    let t1 = Instant::now();
    let slow_req = tokio::spawn(async move {
        send_via_http_proxy(
            proxy_addr,
            Method::POST,
            &url_c,
            vec![],
            Bytes::from(vec![b'Q'; 16_000]),
        )
        .await
    });

    // Wait briefly so flow enters delayMs, then pause and immediately resume
    tokio::time::sleep(Duration::from_millis(40)).await;
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();

    let (status2, _, body2) = tokio::time::timeout(Duration::from_secs(2), slow_req)
        .await
        .expect("pause must immediately cancel delayMs and bandwidth throttling")
        .unwrap()
        .unwrap();
    assert_eq!(status2, 200);
    assert_eq!(body2.as_ref(), vec![b'Q'; 16_000].as_slice());
    assert!(
        t1.elapsed() < Duration::from_secs(1),
        "paused flow took too long: {:?}",
        t1.elapsed()
    );

    // 3) Mid-download throttling (delayMs = 0, downloadKbps = 1) also cancels immediately on pause
    {
        let mut st = state.lock();
        st.traffic_tools.network.delay_ms = 0;
        st.traffic_tools.network.upload_kbps = 0;
        st.traffic_tools.network.download_kbps = 1;
        st.changed(None);
    }
    let url_dl = url.clone();
    let t2 = Instant::now();
    let dl_req = tokio::spawn(async move {
        send_via_http_proxy(proxy_addr, Method::GET, &url_dl, vec![], Bytes::new()).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let (status3, _, body3) = tokio::time::timeout(Duration::from_secs(2), dl_req)
        .await
        .expect("pause must cancel active download throttling")
        .unwrap()
        .unwrap();
    assert_eq!(status3, 200);
    assert_eq!(body3.as_ref(), payload.as_slice());
    assert!(t2.elapsed() < Duration::from_secs(1));

    proxy.stop(None).await;
}

/// Resolver that takes `delay` and records when each lookup finished.
struct SlowAttributionResolver {
    delay: Duration,
    finished: Mutex<Vec<Instant>>,
}

impl AppAttributionResolver for SlowAttributionResolver {
    fn resolve_client(
        &self,
        _client_host: &str,
        _client_port: u16,
        _proxy_port: u16,
    ) -> Option<AppAttributionResult> {
        std::thread::sleep(self.delay);
        self.finished.lock().push(Instant::now());
        Some(AppAttributionResult {
            client_is_local: Some(true),
            application: Some(ApplicationInfo {
                id: Some("app:7".into()),
                name: Some("SampleApp".into()),
                kind: Some("application".into()),
                pid: Some(7),
                bundle_id: Some("com.example.sampleapp".into()),
                platform: Some("iosSimulator".into()),
                icon: None,
                extra: Default::default(),
            }),
            device: DeviceIdentity {
                device_id: Some("ios-simulator:00000000-0000-4000-8000-000000000002".into()),
                device_name: Some("iPhone Example (iOS 18.0)".into()),
                device_kind: Some("iosSimulator".into()),
            },
        })
    }

    fn resolve_icon(&self, _app_id: &str) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn proxy_generated_reply_waits_for_pending_client_attribution() {
    let origin = spawn_http_origin(|_req| async move {
        Response::builder()
            .status(200)
            .body(boxed_bytes("ok"))
            .unwrap()
    })
    .await;
    let resolver = Arc::new(SlowAttributionResolver {
        delay: Duration::from_millis(300),
        finished: Mutex::new(Vec::new()),
    });
    let dir = TempDir::new("attribution-hold");
    let (proxy, state) = make_proxy_with_config(
        &dir,
        vec![],
        Some(Arc::clone(&resolver) as Arc<dyn AppAttributionResolver>),
        0,
    );
    let proxy_addr = proxy.start().await.unwrap();

    // A refused upstream gets an immediate proxy-generated 502. The client may close the
    // connection after it, so the reply must wait for the socket owner lookup.
    let refused_url = format!("http://127.0.0.1:{}/events", free_port());
    let (status, _, _) =
        send_via_http_proxy(proxy_addr, Method::POST, &refused_url, vec![], Bytes::new())
            .await
            .unwrap();
    let replied_at = Instant::now();
    assert_eq!(status, 502);
    let lookup_done = *resolver.finished.lock().first().expect("lookup finished");
    assert!(
        lookup_done <= replied_at,
        "502 was sent before attribution settled"
    );
    let record = state
        .lock()
        .records
        .values()
        .find(|r| r.url.ends_with("/events"))
        .cloned()
        .expect("error capture");
    assert_eq!(
        record.device_id.as_deref(),
        Some("ios-simulator:00000000-0000-4000-8000-000000000002")
    );
    assert!(record.application.is_some());

    // An upstream reply on a keep-alive connection is not delayed.
    let ok_url = format!("http://127.0.0.1:{}/ok", origin.port());
    let started = Instant::now();
    let (status, _, _) =
        send_via_http_proxy(proxy_addr, Method::GET, &ok_url, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status, 200);
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "upstream reply was held for attribution"
    );

    proxy.stop(None).await;
}

#[tokio::test]
async fn requests_addressed_to_the_proxy_itself_are_refused_instead_of_looping() {
    let dir = TempDir::new("proxy-loop");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    // Absolute-form request whose target is the proxy's own listener.
    let self_url = format!("http://127.0.0.1:{}/loop-absolute", proxy_addr.port());
    let (status, _, body) = tokio::time::timeout(
        Duration::from_secs(5),
        send_via_http_proxy(proxy_addr, Method::GET, &self_url, vec![], Bytes::new()),
    )
    .await
    .expect("self-addressed request must not hang")
    .unwrap();
    assert_eq!(status, 502);
    assert!(String::from_utf8_lossy(&body).contains("Proxy loop"));

    // Origin-form request that names the proxy only in its Host header.
    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    let raw = format!(
        "GET /loop-origin HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        proxy_addr.port()
    );
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .expect("origin-form self request must not hang")
        .unwrap();
    let response = String::from_utf8_lossy(&response);
    assert!(response.starts_with("HTTP/1.1 502"), "{response}");
    assert!(response.contains("Proxy loop"));

    // Each request produced one capture; nothing recursed.
    let looped = state
        .lock()
        .records
        .values()
        .filter(|r| r.url.contains("/loop-"))
        .count();
    assert_eq!(looped, 2);

    proxy.stop(None).await;
}
