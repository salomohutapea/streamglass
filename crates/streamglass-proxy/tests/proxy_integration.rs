//! Comprehensive async integration tests for `streamglass-proxy`.

use std::io::Write as _;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use http::{Method, Request, Response};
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
    BlockRule, CustomFieldScriptRequest, EngineState, GateResolution, HeaderOp, MapLocalRule,
    MapRemoteRule, RewriteRule, Rule, SettingsUpdate,
};
use streamglass_proxy::{
    CertAuthority, PausedSseQueue, ProxyConfig, ProxyEvent, ProxyRuntime, ReplayRequestInput,
    SandboxScriptBridge, SharedProxyState, StartRepeatJobRequest, TlsFailureTracker,
    ring_crypto_provider,
};
use streamglass_scripts::ScriptSandbox;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-proxy-test-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_proxy(
    dir: &TempDir,
    extra_roots: Vec<CertificateDer<'static>>,
) -> (ProxyRuntime, SharedProxyState) {
    let mut engine = EngineState::open(&dir.path, 47821, None).expect("open engine state");
    engine.settings.listen_host = "127.0.0.1".to_string();
    engine.settings.proxy_port = 0; // ephemeral OS port
    engine.settings.proxy_enabled = true;
    let state: SharedProxyState = Arc::new(Mutex::new(engine));
    let mut cfg = ProxyConfig::new(dir.path.join("mitmproxy"));
    cfg.extra_upstream_roots = extra_roots;
    let proxy = ProxyRuntime::with_config(Arc::clone(&state), cfg).expect("create proxy");
    (proxy, state)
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
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    addr
}

struct TestHttpsOrigin {
    addr: SocketAddr,
    ca_cert_der: CertificateDer<'static>,
    ca_cert_pem: String,
}

async fn spawn_https_origin<F, Fut>(host: &str, handler: F) -> TestHttpsOrigin
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<
            Output = Response<http_body_util::combinators::BoxBody<Bytes, std::io::Error>>,
        > + Send
        + 'static,
{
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

    let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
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
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let acc = acceptor.clone();
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let Ok(tls) = acc.accept(tcp).await else {
                    return;
                };
                let svc = service_fn(move |req| {
                    let h2 = Arc::clone(&h);
                    async move { Ok::<_, std::io::Error>(h2(req).await) }
                });
                let _ = server_auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            });
        }
    });

    TestHttpsOrigin {
        addr,
        ca_cert_der,
        ca_cert_pem,
    }
}

fn boxed_text(text: &str) -> http_body_util::combinators::BoxBody<Bytes, std::io::Error> {
    Full::new(Bytes::from(text.as_bytes().to_vec()))
        .map_err(|never| match never {})
        .boxed()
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

fn tls_connector_trusting_pem(pem: &str) -> TlsConnector {
    let mut store = RootCertStore::empty();
    let mut cursor = std::io::Cursor::new(pem.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        store.add(cert.unwrap()).unwrap();
    }
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(store)
        .with_no_client_auth();
    TlsConnector::from(Arc::new(cfg))
}

// ---------------------------------------------------------------------------
// 1. CA generation, 0o600 permissions, reload, DNS & IP SAN signing, LRU cache
// ---------------------------------------------------------------------------

#[test]
fn ca_load_or_generate_persists_0600_and_signs_dns_and_ip_sans() {
    let dir = TempDir::new("ca");
    let confdir = dir.path.join("mitmproxy");

    let ca1 = CertAuthority::load_or_generate(&confdir).expect("generate CA");
    assert!(ca1.ca_pem_path().exists());
    assert!(ca1.ca_cert_path().exists());
    assert!(ca1.public_ca_pem().contains("BEGIN CERTIFICATE"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(ca1.ca_pem_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "mitmproxy-ca.pem must be 0o600");
    }

    // Reload existing CA
    let ca2 = CertAuthority::load_or_generate(&confdir).expect("reload CA");
    assert_eq!(ca1.public_ca_pem(), ca2.public_ca_pem());

    // Sign DNS and IP SANs + LRU cache hit
    let dns1 = ca2.certified_key_for_host("api.example.test").unwrap();
    let dns2 = ca2.certified_key_for_host("API.EXAMPLE.TEST").unwrap();
    assert!(
        Arc::ptr_eq(&dns1, &dns2),
        "LRU cache should return same Arc"
    );
    assert_eq!(dns1.cert.len(), 2);

    let ip_v4 = ca2.certified_key_for_host("127.0.0.1").unwrap();
    let ip_v6 = ca2.certified_key_for_host("[::1]").unwrap();
    assert_eq!(ip_v4.cert.len(), 2);
    assert_eq!(ip_v6.cert.len(), 2);
}

#[test]
fn ca_loads_mitmproxy_pkcs1_rsa_ca_and_signs_leaf() {
    let Ok(ver) = std::process::Command::new("openssl")
        .arg("version")
        .output()
    else {
        return;
    };
    if !ver.status.success() {
        return;
    }

    let dir = TempDir::new("ca-pkcs1");
    let raw_key = dir.path.join("raw.key");
    let rsa_key = dir.path.join("rsa.key");
    let cert_file = dir.path.join("ca.crt");

    let keygen = std::process::Command::new("openssl")
        .args(["genrsa", "-out"])
        .arg(&raw_key)
        .arg("2048")
        .output()
        .expect("run openssl genrsa");
    assert!(keygen.status.success(), "openssl genrsa failed");

    let mut key_pem = std::fs::read_to_string(&raw_key).expect("read raw key");
    let active_key_path = if key_pem.contains("BEGIN RSA PRIVATE KEY") {
        &raw_key
    } else {
        let conv = std::process::Command::new("openssl")
            .args(["rsa", "-traditional", "-in"])
            .arg(&raw_key)
            .arg("-out")
            .arg(&rsa_key)
            .output()
            .expect("run openssl rsa -traditional");
        assert!(conv.status.success(), "openssl rsa -traditional failed");
        key_pem = std::fs::read_to_string(&rsa_key).expect("read converted key");
        &rsa_key
    };
    assert!(
        key_pem.contains("BEGIN RSA PRIVATE KEY"),
        "expected PKCS#1 RSA private key header"
    );

    let req = std::process::Command::new("openssl")
        .args(["req", "-x509", "-new", "-key"])
        .arg(active_key_path)
        .args([
            "-sha256",
            "-days",
            "1",
            "-subj",
            "/CN=mitmproxy/O=mitmproxy",
            "-out",
        ])
        .arg(&cert_file)
        .output()
        .expect("run openssl req -x509");
    assert!(req.status.success(), "openssl req -x509 failed");
    let cert_pem = std::fs::read_to_string(&cert_file).expect("read cert");

    let confdir = dir.path.join("mitmproxy");
    std::fs::create_dir_all(&confdir).unwrap();
    std::fs::write(
        confdir.join("mitmproxy-ca.pem"),
        format!("{key_pem}{cert_pem}"),
    )
    .unwrap();
    std::fs::write(confdir.join("mitmproxy-ca-cert.pem"), &cert_pem).unwrap();

    let ca = CertAuthority::load_or_generate(&confdir).expect("load PKCS#1 RSA CA");
    let leaf = ca
        .certified_key_for_host("api.example.test")
        .expect("sign leaf with RSA CA");
    assert_eq!(leaf.cert.len(), 2);
}

// ---------------------------------------------------------------------------
// 2. Plain HTTP capture + Block / Map Local / Map Remote / Rewrite rules
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plain_http_capture_and_block_map_local_map_remote_rewrite_precedence() {
    let origin1_hits = Arc::new(AtomicUsize::new(0));
    let o1_hits_c = Arc::clone(&origin1_hits);
    let origin1 = spawn_http_origin(move |req| {
        let hits = Arc::clone(&o1_hits_c);
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            let path = req.uri().path().to_string();
            let body = format!(r#"{{"origin":"one","path":"{path}"}}"#);
            Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .header("x-origin", "one")
                .body(boxed_text(&body))
                .unwrap()
        }
    })
    .await;

    let origin2 = spawn_http_origin(move |req| async move {
        let path = req.uri().path().to_string();
        let x_remote = req
            .headers()
            .get("x-remote-hdr")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let body = format!(r#"{{"origin":"two","path":"{path}","hdr":"{x_remote}"}}"#);
        Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(boxed_text(&body))
            .unwrap()
    })
    .await;

    let dir = TempDir::new("http-rules");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.expect("start proxy");

    // 1) Plain HTTP capture
    let url_hello = format!("http://127.0.0.1:{}/hello", origin1.port());
    let (status, _, body) =
        send_via_http_proxy(proxy_addr, Method::GET, &url_hello, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("\"origin\":\"one\""));
    assert_eq!(origin1_hits.load(Ordering::SeqCst), 1);

    {
        let st = state.lock();
        assert_eq!(st.records.len(), 1);
        let rec = st.records.values().next().unwrap();
        assert_eq!(rec.state, "complete");
        assert_eq!(rec.status_code, Some(200));
        assert!(rec.timings.is_some());
    }

    // 2) Block rule (respond) takes precedence over Map Local & never hits origin
    {
        let mut st = state.lock();
        st.traffic_tools.block_rules = vec![BlockRule {
            id: "blk-1".into(),
            name: "Block Secret".into(),
            enabled: true,
            method: "*".into(),
            pattern: "*/blocked*".into(),
            group: None,
            action: "respond".into(),
            status_code: 451,
            body: Some("Blocked by policy".into()),
        }];
        st.traffic_tools.map_local_rules = vec![
            MapLocalRule {
                id: "ml-blocked".into(),
                name: "Should Lose To Block".into(),
                enabled: true,
                method: "*".into(),
                pattern: "*/blocked*".into(),
                status_code: 200,
                headers: vec![],
                body_base64: base64::engine::general_purpose::STANDARD.encode(b"local"),
                file_name: None,
                event_delays_ms: None,
            },
            MapLocalRule {
                id: "ml-1".into(),
                name: "Mock Local".into(),
                enabled: true,
                method: "GET".into(),
                pattern: "*/mocked*".into(),
                status_code: 201,
                headers: vec![("x-mock".into(), "yes".into())],
                body_base64: base64::engine::general_purpose::STANDARD.encode(b"mock-body"),
                file_name: None,
                event_delays_ms: None,
            },
        ];
        st.changed(None);
    }

    let url_blocked = format!("http://127.0.0.1:{}/blocked", origin1.port());
    let (status_b, _, body_b) =
        send_via_http_proxy(proxy_addr, Method::GET, &url_blocked, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status_b, 451);
    assert_eq!(body_b.as_ref(), b"Blocked by policy");
    assert_eq!(origin1_hits.load(Ordering::SeqCst), 1);

    // 3) Map Local responds without touching origin
    let url_mocked = format!("http://127.0.0.1:{}/mocked", origin1.port());
    let (status_m, hdrs_m, body_m) =
        send_via_http_proxy(proxy_addr, Method::GET, &url_mocked, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status_m, 201);
    assert_eq!(body_m.as_ref(), b"mock-body");
    assert!(hdrs_m.iter().any(|(k, v)| k == "x-mock" && v == "yes"));
    assert_eq!(origin1_hits.load(Ordering::SeqCst), 1);

    // 4) Map Remote + Request/Response Rewrite
    {
        let mut st = state.lock();
        st.traffic_tools.map_remote_rules = vec![MapRemoteRule {
            id: "mr-1".into(),
            name: "To Origin 2".into(),
            enabled: true,
            method: "*".into(),
            pattern: "*/v1/*".into(),
            group: None,
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: Some(origin2.port()),
            path_from: Some("/v1".into()),
            path_to: Some("/v2".into()),
            keep_host: Some(false),
            header_ops: Some(vec![HeaderOp {
                op: "set".into(),
                name: "x-remote-hdr".into(),
                value: Some("remapped".into()),
            }]),
        }];
        st.traffic_tools.rewrite_rules = vec![RewriteRule {
            id: "rw-1".into(),
            name: "Rewrite Body & Status".into(),
            enabled: true,
            method: "*".into(),
            pattern: "*/v1/*".into(), // matches original URL before Map Remote!
            group: None,
            phase: "response".into(),
            header_ops: Some(vec![HeaderOp {
                op: "set".into(),
                name: "x-rewritten".into(),
                value: Some("true".into()),
            }]),
            status_code: Some(202),
            body_find: Some("remapped".into()),
            body_replace: Some("rewritten-ok".into()),
        }];
        st.changed(None);
    }

    let url_v1 = format!("http://127.0.0.1:{}/v1/items", origin1.port());
    let (status_r, hdrs_r, body_r) =
        send_via_http_proxy(proxy_addr, Method::GET, &url_v1, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status_r, 202);
    assert!(
        hdrs_r
            .iter()
            .any(|(k, v)| k == "x-rewritten" && v == "true")
    );
    let body_r_str = String::from_utf8_lossy(&body_r);
    assert!(body_r_str.contains("\"origin\":\"two\""));
    assert!(body_r_str.contains("\"path\":\"/v2/items\""));
    assert!(body_r_str.contains("rewritten-ok"));
    assert_eq!(origin1_hits.load(Ordering::SeqCst), 1);

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 3. HTTPS allowlisted MITM vs non-allowlisted opaque CONNECT + TLS failures
// ---------------------------------------------------------------------------

#[tokio::test]
async fn https_allowlisted_mitm_vs_opaque_tunnel_and_tls_failures() {
    let origin = spawn_https_origin("localhost", |req| async move {
        let p = req.uri().path().to_string();
        Response::builder()
            .status(200)
            .header("content-type", "text/plain")
            .body(boxed_text(&format!("secret-path:{p}")))
            .unwrap()
    })
    .await;

    let dir = TempDir::new("https-mitm");
    let (proxy, state) = make_proxy(&dir, vec![origin.ca_cert_der.clone()]);
    let proxy_addr = proxy.start().await.expect("start proxy");
    let authority = format!("127.0.0.1:{}", origin.addr.port());

    // A. Non-allowlisted (empty tlsDomains) -> Opaque CONNECT tunnel
    let tunnel_stream = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let origin_connector = tls_connector_trusting_pem(&origin.ca_cert_pem);
    let server_name = ServerName::try_from("127.0.0.1").unwrap();
    let tls_stream = origin_connector
        .connect(server_name, tunnel_stream)
        .await
        .unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(tls_stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender
        .send_request(
            Request::builder()
                .uri("/opaque")
                .header("Host", &authority)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), b"secret-path:/opaque");
    drop(sender);
    tokio::time::sleep(Duration::from_millis(50)).await;

    {
        let st = state.lock();
        let tunnel_rec = st.records.values().find(|r| r.kind == "tunnel").unwrap();
        assert_eq!(tunnel_rec.ssl_inspected, Some(false));
        assert_eq!(tunnel_rec.method, "CONNECT");
    }

    // B. Allowlisted -> MITM SSL inspection
    proxy
        .apply_settings_update(SettingsUpdate {
            tls_domains: Some(vec!["127.0.0.1".to_string()]),
            ..Default::default()
        })
        .await
        .unwrap();

    let mitm_stream = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let mitm_connector = tls_connector_trusting_pem(proxy.public_ca_pem());
    let server_name = ServerName::try_from("127.0.0.1").unwrap();
    let mitm_tls = mitm_connector
        .connect(server_name, mitm_stream)
        .await
        .unwrap();
    let (mut mitm_sender, mitm_conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(mitm_tls))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = mitm_conn.await;
    });
    let resp2 = mitm_sender
        .send_request(
            Request::builder()
                .uri("/mitm-inspected")
                .header("Host", &authority)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), 200);
    let body2 = resp2.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body2.as_ref(), b"secret-path:/mitm-inspected");
    drop(mitm_sender);
    tokio::time::sleep(Duration::from_millis(50)).await;

    {
        let st = state.lock();
        let mitm_rec = st
            .records
            .values()
            .find(|r| r.url.contains("/mitm-inspected"))
            .expect("MITM HTTP record");
        assert_eq!(mitm_rec.ssl_inspected, Some(true));
        assert_eq!(mitm_rec.state, "complete");
    }

    // C. Client rejects MITM CA -> 1st UnknownCA classifies untrusted-ca; 2nd on known-ok device classifies pinning
    let untrusted_connector = tls_connector_trusting_pem(&origin.ca_cert_pem); // trusts origin, NOT proxy CA!
    let untrusted_stream = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let fail_res = untrusted_connector
        .connect(ServerName::try_from("127.0.0.1").unwrap(), untrusted_stream)
        .await;
    assert!(fail_res.is_err());
    tokio::time::sleep(Duration::from_millis(50)).await;

    {
        let st = state.lock();
        let failed = st
            .records
            .values()
            .find(|r| r.tls_failure.is_some())
            .expect("First TLS failure recorded");
        assert_eq!(failed.state, "error");
        let tf = failed.tls_failure.as_ref().unwrap();
        assert_eq!(tf.side, "client");
        assert_eq!(tf.likely_cause, "untrusted-ca");
    }

    let pinning_stream = open_connect_tunnel(proxy_addr, &authority).await.unwrap();
    let fail_res2 = untrusted_connector
        .connect(ServerName::try_from("127.0.0.1").unwrap(), pinning_stream)
        .await;
    assert!(fail_res2.is_err());
    tokio::time::sleep(Duration::from_millis(50)).await;

    {
        let st = state.lock();
        let has_pinning = st.records.values().any(|r| {
            r.state == "error"
                && r.tls_failure
                    .as_ref()
                    .is_some_and(|tf| tf.side == "client" && tf.likely_cause == "pinning")
        });
        assert!(
            has_pinning,
            "Repeated rejection on ok device should classify pinning"
        );
    }

    // Unit check for TlsFailureTracker untrusted-ca on a fresh device
    let tracker = TlsFailureTracker::new();
    assert_eq!(
        tracker.classify_failure(
            "client",
            "received fatal alert: UnknownCA",
            "10.0.0.5",
            "a.test"
        ),
        "untrusted-ca"
    );
    tracker.record_client_success("10.0.0.5");
    assert_eq!(
        tracker.classify_failure("client", "unexpected EOF", "10.0.0.5", "a.test"),
        "pinning"
    );

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 4. Streaming gzipped SSE incremental + script edit + retention never truncates
// ---------------------------------------------------------------------------

#[tokio::test]
async fn streaming_gzipped_sse_incremental_edit_and_never_truncates() {
    let (ev2_tx, ev2_rx) = mpsc::channel::<()>(1);
    let ev2_rx = Arc::new(tokio::sync::Mutex::new(Some(ev2_rx)));

    let origin = spawn_http_origin(move |req| {
        let rx_holder = Arc::clone(&ev2_rx);
        async move {
            let path = req.uri().path().to_string();
            let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(16);

            if path == "/sse-gzip" {
                let rx_opt = rx_holder.lock().await.take();
                let (stx, srx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(16);
                tokio::spawn(async move {
                    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
                    gz.write_all(b"event: message\ndata: first\n\n").unwrap();
                    gz.flush().unwrap();
                    let first_bytes = std::mem::take(gz.get_mut());
                    let _ = stx.send(Ok(Frame::data(Bytes::from(first_bytes)))).await;

                    if let Some(mut gate_rx) = rx_opt {
                        let _ = gate_rx.recv().await;
                    }
                    gz.write_all(b"event: message\ndata: second\n\n").unwrap();
                    let final_bytes = gz.finish().unwrap();
                    let _ = stx.send(Ok(Frame::data(Bytes::from(final_bytes)))).await;
                });
                let stream = futures_util::stream::unfold(srx, |mut r| async move {
                    r.recv().await.map(|item| (item, r))
                });
                return Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .header("content-encoding", "gzip")
                    .body(http_body_util::combinators::BoxBody::new(StreamBody::new(
                        stream,
                    )))
                    .unwrap();
            }

            // Large SSE > 17 MiB to exceed MAX_CAPTURE/2 (16 MiB) retention limit
            tokio::spawn(async move {
                let payload = "x".repeat(512 * 1024);
                for i in 0..35 {
                    let frame = format!("event: chunk\ndata: {i}:{payload}\n\n");
                    if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                        break;
                    }
                }
            });
            let stream = futures_util::stream::unfold(rx, |mut r| async move {
                r.recv().await.map(|item| (item, r))
            });
            Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(http_body_util::combinators::BoxBody::new(StreamBody::new(
                    stream,
                )))
                .unwrap()
        }
    })
    .await;

    let dir = TempDir::new("sse");
    let (proxy, state) = make_proxy(&dir, vec![]);
    {
        let mut st = state.lock();
        st.rules = vec![Rule {
            id: "ev-script".into(),
            pattern: "*/sse-gzip*".into(),
            method: "*".into(),
            stages: vec!["event".into()],
            script: Some(
                r#"function onEvent(ctx, url, req, ev) { return { ...ev, data: ev.data + "-edited" }; }"#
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

    // 1) Incremental gzipped SSE + QuickJS onEvent edit
    let stream = TcpStream::connect(proxy_addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let url = format!("http://127.0.0.1:{}/sse-gzip", origin.port());
    let resp = sender
        .send_request(
            Request::builder()
                .uri(&url)
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.headers().get("content-encoding").is_none());

    let mut body = resp.into_body();
    let mut got_first = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let frame = tokio::time::timeout(
            Duration::from_secs(3),
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)),
        )
        .await
        .expect("first SSE event must arrive incrementally before second is sent");
        if let Some(Ok(f)) = frame
            && let Ok(d) = f.into_data()
        {
            got_first.extend_from_slice(&d);
            if String::from_utf8_lossy(&got_first).contains("first-edited") {
                break;
            }
        }
    }
    assert!(
        String::from_utf8_lossy(&got_first).contains("data: first-edited"),
        "expected incremental first-edited event, got: {}",
        String::from_utf8_lossy(&got_first)
    );

    // Release second event
    ev2_tx.send(()).await.unwrap();
    let rest = body.collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&rest).contains("data: second-edited"));

    tokio::time::sleep(Duration::from_millis(80)).await;
    {
        let st = state.lock();
        let rec = st
            .records
            .values()
            .find(|r| r.url.contains("/sse-gzip"))
            .unwrap();
        assert_eq!(rec.state, "complete");
        assert_eq!(rec.event_count, 2);
        assert_eq!(rec.events.len(), 2);
        assert_eq!(rec.events[0].data.as_deref(), Some("first-edited"));
        assert_eq!(rec.events[1].data.as_deref(), Some("second-edited"));
    }

    // 2) Huge SSE stream (> 16 MiB MAX_CAPTURE/2) NEVER truncates forwarded bytes!
    let huge_url = format!("http://127.0.0.1:{}/sse-huge", origin.port());
    let (status_h, _, body_h) =
        send_via_http_proxy(proxy_addr, Method::GET, &huge_url, vec![], Bytes::new())
            .await
            .unwrap();
    assert_eq!(status_h, 200);
    let expected_min = 35 * 512 * 1024;
    assert!(
        body_h.len() > expected_min,
        "forwarded bytes must never be truncated (got {}, expected > {})",
        body_h.len(),
        expected_min
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    {
        let st = state.lock();
        let rec = st
            .records
            .values()
            .find(|r| r.url.contains("/sse-huge"))
            .unwrap();
        assert_eq!(rec.state, "complete");
        assert_eq!(rec.event_count, 35);
        assert_eq!(rec.capture_warning, None);
        assert!(rec.events.len() < 35);
        assert!(rec.events_file.is_some());
        assert_eq!(
            rec.events.len() as u64 + rec.spilled_event_count.unwrap_or(0),
            35
        );
        let all_events = st
            .load_all_events(&rec.id)
            .expect("load spilled SSE events");
        assert_eq!(all_events.len(), 35);
        assert_eq!(all_events.last().unwrap().sequence, 35);
    }

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 5. Breakpoint gate pause + resolve edited response + pause passthrough restoration
// ---------------------------------------------------------------------------

#[tokio::test]
async fn breakpoint_gate_resolve_edited_response_and_pause_restoration() {
    let origin = spawn_http_origin(|_req| async move {
        Response::builder()
            .status(200)
            .header("content-type", "text/plain")
            .body(boxed_text("real-origin-response"))
            .unwrap()
    })
    .await;

    let dir = TempDir::new("gates");
    let (proxy, state) = make_proxy(&dir, vec![]);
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
        st.changed(None);
    }
    let mut events_rx = proxy.subscribe();
    let proxy_addr = proxy.start().await.expect("start proxy");

    // 1) Pause at response breakpoint, edit body & status, resolve Continue
    let url = format!("http://127.0.0.1:{}/item", origin.port());
    let url1 = url.clone();
    let req_fut = tokio::spawn(async move {
        send_via_http_proxy(proxy_addr, Method::GET, &url1, vec![], Bytes::new()).await
    });

    let gate = loop {
        match tokio::time::timeout(Duration::from_secs(3), events_rx.recv()).await {
            Ok(Ok(ProxyEvent::GateOpened { gate })) => break gate,
            Ok(Ok(_)) => continue,
            other => panic!("expected GateOpened, got {other:?}"),
        }
    };
    assert_eq!(gate.stage, "response");
    {
        let st = state.lock();
        assert_eq!(st.pending_summary().len(), 1);
        assert_eq!(st.records[&gate.record_id].state, "paused");
    }

    let mut edited = gate.value.clone();
    edited["statusCode"] = serde_json::json!(203);
    edited["body"] = serde_json::json!("edited-at-breakpoint");
    proxy
        .resolve_gate(
            &gate.token,
            GateResolution::Continue {
                value: Some(edited),
                decoded: None,
                mcp: false,
                approval: None,
            },
        )
        .unwrap();

    let (status, _, body) = req_fut.await.unwrap().unwrap();
    assert_eq!(status, 203);
    assert_eq!(body.as_ref(), b"edited-at-breakpoint");

    // 2) Map Local + response breakpoint -> pausing capture restores original request & fetches origin!
    {
        let mut st = state.lock();
        st.traffic_tools.map_local_rules = vec![MapLocalRule {
            id: "ml-gate".into(),
            name: "Local Gated".into(),
            enabled: true,
            method: "*".into(),
            pattern: "*".into(),
            status_code: 299,
            headers: vec![],
            body_base64: base64::engine::general_purpose::STANDARD.encode(b"stale-local"),
            file_name: None,
            event_delays_ms: None,
        }];
        st.changed(None);
    }

    let url2 = url.clone();
    let req_fut2 = tokio::spawn(async move {
        send_via_http_proxy(proxy_addr, Method::GET, &url2, vec![], Bytes::new()).await
    });

    let gate2 = loop {
        match tokio::time::timeout(Duration::from_secs(3), events_rx.recv()).await {
            Ok(Ok(ProxyEvent::GateOpened { gate })) => break gate,
            Ok(Ok(_)) => continue,
            other => panic!("expected GateOpened 2, got {other:?}"),
        }
    };
    assert_eq!(gate2.value["statusCode"], 299);

    // Pause capture while gate is open -> Map Local must be dropped and real origin fetched!
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    let (status2, _, body2) = req_fut2.await.unwrap().unwrap();
    assert_eq!(status2, 200);
    assert_eq!(body2.as_ref(), b"real-origin-response");

    proxy.stop(None).await;
}

// ---------------------------------------------------------------------------
// 6. Replay, Repeat job progress/cancellation, LAN device closure, wake, Sandbox bridge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn replay_repeat_job_cancellation_and_lan_device_closure() {
    let origin = spawn_http_origin(|req| async move {
        let p = req.uri().path().to_string();
        Response::builder()
            .status(200)
            .body(boxed_text(&format!("ok:{p}")))
            .unwrap()
    })
    .await;

    let dir = TempDir::new("replay-lan");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.expect("start proxy");

    // 1) Single replay
    let url = format!("http://127.0.0.1:{}/replay-one", origin.port());
    let flow_id = proxy
        .replay_request(ReplayRequestInput {
            url: url.clone(),
            method: "GET".into(),
            headers: vec![],
            body_base64: String::new(),
        })
        .unwrap();

    tokio::time::sleep(Duration::from_millis(80)).await;
    {
        let st = state.lock();
        let rec = st.records.get(&flow_id).expect("replay capture recorded");
        assert_eq!(rec.state, "complete");
        assert_eq!(rec.status_code, Some(200));
    }

    // 2) Repeat job progress + cancellation
    let job = proxy
        .start_repeat_job(StartRepeatJobRequest {
            request: ReplayRequestInput {
                url: format!("http://127.0.0.1:{}/repeat", origin.port()),
                method: "GET".into(),
                headers: vec![],
                body_base64: String::new(),
            },
            count: 20,
            interval_ms: 40,
            timeout_ms: 5000,
            stop_on_error: false,
            confirm_send: true,
        })
        .unwrap();
    assert_eq!(job.state, "running");

    tokio::time::sleep(Duration::from_millis(90)).await;
    let cancelled = proxy.cancel_repeat_job(&job.id).await.unwrap();
    assert_eq!(cancelled.state, "cancelled");
    assert!(cancelled.results.len() < 20);

    // 3) PausedSseQueue 8 MiB / 4096 bounds + SandboxScriptBridge custom field runner
    let mut pq = PausedSseQueue::new();
    assert!(pq.push(vec![1u8; 10], 10).is_ok());
    assert!(
        pq.push(vec![0u8; 9 * 1024 * 1024], 9 * 1024 * 1024)
            .is_err()
    );

    let bridge = SandboxScriptBridge::new(Arc::new(ScriptSandbox::new()));
    use streamglass_core::CustomFieldScriptRunner as _;
    let field_res = bridge
        .evaluate_custom_field(CustomFieldScriptRequest {
            source: "function onCustomField(vals, ctx) { return vals.map(v => v.toUpperCase()); }"
                .into(),
            values: vec!["abc".into()],
            name: "upper".into(),
            url: "https://example.test/".into(),
            method: "GET".into(),
        })
        .unwrap();
    assert_eq!(field_res, vec![serde_json::json!("ABC")]);

    // 4) LAN device approval -> remove device closes live connections + wake()
    let raw_conn = TcpStream::connect(proxy_addr).await.unwrap();
    let _local_port = raw_conn.local_addr().unwrap().port();
    // Allow accept_loop to accept and register the connection before invoking wake()
    tokio::time::sleep(Duration::from_millis(50)).await;
    let wake_res = proxy.wake().await.unwrap();
    assert!(!wake_res.restarted_listener);
    assert!(wake_res.closed_connections >= 1);
    drop(raw_conn);

    // Verify LAN guard registration + device removal closes registered connection
    {
        let mut st = state.lock();
        st.settings.lan_devices = vec!["192.168.1.77".to_string()];
        st.settings
            .lan_device_approvals
            .insert("192.168.1.77".to_string(), 1_000_000_000.0);
        st.lan_guard
            .register_connection("lan-conn-1", "192.168.1.77");
        let ids = st
            .lan_guard
            .connections_for_devices(&["192.168.1.77".to_string()]);
        assert_eq!(ids, vec!["lan-conn-1".to_string()]);
    }
    let outcome = proxy
        .apply_settings_update(SettingsUpdate {
            lan_devices: Some(vec![]),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        outcome.removed_lan_devices,
        vec!["192.168.1.77".to_string()]
    );
    assert_eq!(
        outcome.closed_connection_ids,
        vec!["lan-conn-1".to_string()]
    );

    proxy.stop(None).await;
}
