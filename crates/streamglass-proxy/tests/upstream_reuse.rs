//! Upstream connection reuse: keep-alive clients keep one server connection per client connection,
//! like mitmproxy, without breaking SSE, pass-through, HTTPS inspection, or close propagation.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, Response};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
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
use streamglass_core::{EngineState, SettingsUpdate};
use streamglass_proxy::{ProxyConfig, ProxyRuntime, SharedProxyState, ring_crypto_provider};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use uuid::Uuid;

type TestBody = BoxBody<Bytes, std::io::Error>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-reuse-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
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
    let mut engine = EngineState::open(&dir.path, 47821, None).unwrap();
    engine.settings.listen_host = "127.0.0.1".to_string();
    engine.settings.proxy_port = 0;
    engine.settings.proxy_enabled = true;
    let state: SharedProxyState = Arc::new(Mutex::new(engine));
    let mut cfg = ProxyConfig::new(dir.path.join("mitmproxy"));
    cfg.extra_upstream_roots = extra_roots;
    let proxy = ProxyRuntime::with_config(Arc::clone(&state), cfg).unwrap();
    (proxy, state)
}

fn text(body: &str) -> TestBody {
    Full::new(Bytes::from(body.to_string()))
        .map_err(|n| match n {})
        .boxed()
}

/// Counts accepted and finished upstream connections.
#[derive(Default)]
struct ConnCounter {
    opened: AtomicUsize,
    closed: AtomicUsize,
}

impl ConnCounter {
    fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }
    fn closed(&self) -> usize {
        self.closed.load(Ordering::SeqCst)
    }
}

async fn spawn_origin<F, Fut>(handler: F) -> (SocketAddr, Arc<ConnCounter>)
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Response<TestBody>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(ConnCounter::default());
    let handler = Arc::new(handler);
    let c = Arc::clone(&counter);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            c.opened.fetch_add(1, Ordering::SeqCst);
            let h = Arc::clone(&handler);
            let c2 = Arc::clone(&c);
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let h2 = Arc::clone(&h);
                    async move { Ok::<_, std::io::Error>(h2(req).await) }
                });
                let _ = server_auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
                c2.closed.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    (addr, counter)
}

/// One keep-alive client connection to the proxy.
struct Client {
    sender: hyper::client::conn::http1::SendRequest<TestBody>,
}

impl Client {
    async fn connect<S>(io: S) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (sender, conn) = hyper::client::conn::http1::Builder::new()
            .handshake(TokioIo::new(io))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Self { sender }
    }

    async fn plain(proxy: SocketAddr) -> Self {
        Self::connect(TcpStream::connect(proxy).await.unwrap()).await
    }

    async fn response(
        &mut self,
        method: Method,
        uri: &str,
        host: Option<&str>,
        body: &str,
    ) -> Response<Incoming> {
        self.sender.ready().await.unwrap();
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(host) = host {
            builder = builder.header("host", host);
        }
        self.sender
            .send_request(builder.body(text(body)).unwrap())
            .await
            .unwrap()
    }

    async fn send(
        &mut self,
        method: Method,
        uri: &str,
        host: Option<&str>,
        body: &str,
    ) -> (u16, String) {
        let resp = self.response(method, uri, host, body).await;
        let status = resp.status().as_u16();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn get(&mut self, url: &str) -> (u16, String) {
        self.send(Method::GET, url, None, "").await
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

fn echo_origin()
-> impl Fn(Request<Incoming>) -> std::future::Ready<Response<TestBody>> + Send + Sync + 'static {
    |req: Request<Incoming>| {
        let reply = format!("{} {}", req.method(), req.uri().path());
        std::future::ready(Response::new(text(&reply)))
    }
}

#[tokio::test]
async fn keep_alive_client_reuses_one_upstream_connection_and_records_every_flow() {
    let (origin, counter) = spawn_origin(echo_origin()).await;
    let dir = TempDir::new("reuse");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    let mut client = Client::plain(proxy_addr).await;
    for i in 0..5 {
        let (status, body) = client
            .get(&format!("http://127.0.0.1:{}/get-{i}", origin.port()))
            .await;
        assert_eq!(
            (status, body.as_str()),
            (200, format!("GET /get-{i}").as_str())
        );
    }
    let (status, body) = client
        .send(
            Method::POST,
            &format!("http://127.0.0.1:{}/post", origin.port()),
            None,
            "payload",
        )
        .await;
    assert_eq!((status, body.as_str()), (200, "POST /post"));

    assert_eq!(
        counter.opened(),
        1,
        "six requests on one keep-alive client connection share one upstream connection"
    );

    assert!(
        wait_until(Duration::from_secs(2), || state
            .lock()
            .records
            .values()
            .filter(|r| r.state == "complete")
            .count()
            == 6)
        .await
    );
    {
        let st = state.lock();
        let mut recs: Vec<_> = st
            .records
            .values()
            .filter(|r| r.url.contains(&origin.port().to_string()))
            .collect();
        recs.sort_by(|a, b| a.started_at.partial_cmp(&b.started_at).unwrap());
        let first = recs[0].timings.as_ref().expect("timings");
        assert!(
            first.connect_ms.is_some(),
            "the first request pays the TCP connect"
        );
        for rec in &recs[1..] {
            let t = rec.timings.as_ref().expect("timings");
            assert!(
                t.connect_ms.is_none() && t.tls_ms.is_none(),
                "reused requests report no handshake: {}",
                rec.url
            );
            assert!(t.server_ms.is_some());
        }
        let post = recs.iter().find(|r| r.method == "POST").unwrap();
        assert_eq!(post.request.as_ref().unwrap().body, "payload");
    }

    drop(client);
    assert!(
        wait_until(Duration::from_secs(3), || counter.closed() == 1).await,
        "upstream closes when the client connection closes"
    );
    proxy.stop(None).await;
}

#[tokio::test]
async fn client_connections_never_share_upstream_connections() {
    let (origin, counter) = spawn_origin(echo_origin()).await;
    let dir = TempDir::new("isolation");
    let (proxy, _state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    let url = format!("http://127.0.0.1:{}/x", origin.port());
    let mut a = Client::plain(proxy_addr).await;
    let mut b = Client::plain(proxy_addr).await;
    for _ in 0..3 {
        assert_eq!(a.get(&url).await.0, 200);
        assert_eq!(b.get(&url).await.0, 200);
    }
    assert_eq!(
        counter.opened(),
        2,
        "one upstream connection per client connection"
    );

    drop(a);
    assert!(
        wait_until(Duration::from_secs(3), || counter.closed() == 1).await,
        "closing client A closes only its upstream connection"
    );
    assert_eq!(
        b.get(&url).await.0,
        200,
        "client B keeps working on its own connection"
    );
    assert_eq!(counter.opened(), 2);
    proxy.stop(None).await;
}

#[tokio::test]
async fn connection_close_responses_are_not_reused() {
    let (origin, counter) = spawn_origin(|_req| async {
        Response::builder()
            .header("connection", "close")
            .body(text("bye"))
            .unwrap()
    })
    .await;
    let dir = TempDir::new("conn-close");
    let (proxy, _state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    let mut client = Client::plain(proxy_addr).await;
    for _ in 0..3 {
        assert_eq!(
            client
                .get(&format!("http://127.0.0.1:{}/c", origin.port()))
                .await,
            (200, "bye".to_string())
        );
    }
    assert_eq!(
        counter.opened(),
        3,
        "a server that closes after each response gets a new connection each time"
    );
    proxy.stop(None).await;
}

/// Raw origin that answers one request per connection and then closes without announcing it, as
/// a server with a short keep-alive timeout does.
async fn spawn_one_shot_origin() -> (SocketAddr, Arc<ConnCounter>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(ConnCounter::default());
    let c = Arc::clone(&counter);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            c.opened.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if buf.len() >= end + 4 + len {
                            break;
                        }
                    }
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, counter)
}

#[tokio::test]
async fn server_closed_keep_alive_connection_is_replaced_without_failing_requests() {
    let (origin, counter) = spawn_one_shot_origin().await;
    let dir = TempDir::new("stale");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();
    let url = format!("http://127.0.0.1:{}/s", origin.port());

    let mut client = Client::plain(proxy_addr).await;
    // Back to back: the pooled connection may still look ready when the next request arrives.
    for _ in 0..4 {
        assert_eq!(client.get(&url).await, (200, "ok".to_string()));
    }
    // With a pause the close is noticed first; a non-idempotent POST must still go through.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let (status, body) = client.send(Method::POST, &url, None, "form=1").await;
    assert_eq!((status, body.as_str()), (200, "ok"));
    assert_eq!(counter.opened(), 5);

    assert!(
        wait_until(Duration::from_secs(2), || state
            .lock()
            .records
            .values()
            .filter(|r| r.state == "complete")
            .count()
            == 5)
        .await
    );
    assert!(
        state
            .lock()
            .records
            .values()
            .all(|r| r.status_code == Some(200))
    );
    proxy.stop(None).await;
}

fn sse_body(rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>) -> TestBody {
    let stream =
        futures_util::stream::unfold(
            rx,
            |mut r| async move { r.recv().await.map(|item| (item, r)) },
        );
    BoxBody::new(StreamBody::new(stream))
}

#[tokio::test]
async fn sse_streams_incrementally_on_a_reused_connection_and_frees_it_afterwards() {
    let gate: Arc<tokio::sync::Mutex<Option<mpsc::Receiver<()>>>> =
        Arc::new(tokio::sync::Mutex::new(None));
    let (gate_tx, gate_rx) = mpsc::channel::<()>(1);
    *gate.lock().await = Some(gate_rx);
    let g = Arc::clone(&gate);
    let (origin, counter) = spawn_origin(move |req| {
        let g = Arc::clone(&g);
        async move {
            if req.uri().path() != "/sse" {
                return Response::new(text(&format!("plain {}", req.uri().path())));
            }
            let (tx, rx) = mpsc::channel(8);
            let gate_rx = g.lock().await.take();
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(Frame::data(Bytes::from_static(b"id: 1\ndata: one\n\n"))))
                    .await;
                if let Some(mut gate_rx) = gate_rx {
                    let _ = gate_rx.recv().await;
                }
                let _ = tx
                    .send(Ok(Frame::data(Bytes::from_static(b"id: 2\ndata: two\n\n"))))
                    .await;
                let _ = tx
                    .send(Ok(Frame::data(Bytes::from_static(
                        b"id: 3\ndata: three\n\n",
                    ))))
                    .await;
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(sse_body(rx))
                .unwrap()
        }
    })
    .await;
    let dir = TempDir::new("sse");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();
    let base = format!("http://127.0.0.1:{}", origin.port());

    let mut client = Client::plain(proxy_addr).await;
    assert_eq!(
        client.get(&format!("{base}/before")).await.1,
        "plain /before"
    );

    let resp = client
        .response(Method::GET, &format!("{base}/sse"), None, "")
        .await;
    assert_eq!(resp.status(), 200);
    let mut body = resp.into_body();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("data: one") {
        let frame = tokio::time::timeout(
            Duration::from_secs(3),
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)),
        )
        .await
        .expect("first SSE event arrives before the origin sends the rest")
        .expect("stream open")
        .unwrap();
        if let Ok(data) = frame.into_data() {
            seen.extend_from_slice(&data);
        }
    }
    gate_tx.send(()).await.unwrap();
    let rest = body.collect().await.unwrap().to_bytes();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&seen),
        String::from_utf8_lossy(&rest)
    );
    assert!(
        all.contains("data: two") && all.contains("data: three"),
        "{all}"
    );

    assert_eq!(client.get(&format!("{base}/after")).await.1, "plain /after");
    assert_eq!(
        counter.opened(),
        1,
        "SSE reused the keep-alive connection and released it when the stream ended"
    );

    assert!(
        wait_until(Duration::from_secs(2), || state
            .lock()
            .records
            .values()
            .any(|r| r.url.ends_with("/sse")
                && r.state == "complete"
                && r.event_count == 3))
        .await
    );
    let st = state.lock();
    let rec = st
        .records
        .values()
        .find(|r| r.url.ends_with("/sse"))
        .unwrap();
    let data: Vec<_> = rec
        .events
        .iter()
        .map(|e| e.data.clone().unwrap_or_default())
        .collect();
    assert_eq!(data, ["one", "two", "three"]);
    drop(st);
    proxy.stop(None).await;
}

#[tokio::test]
async fn client_disconnect_mid_sse_closes_the_upstream_stream() {
    let origin_saw_cancel = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&origin_saw_cancel);
    let (origin, counter) = spawn_origin(move |_req| {
        let flag = Arc::clone(&flag);
        async move {
            let (tx, rx) = mpsc::channel(1);
            tokio::spawn(async move {
                for i in 0.. {
                    let ev = format!("data: tick-{i}\n\n");
                    if tx.send(Ok(Frame::data(Bytes::from(ev)))).await.is_err() {
                        flag.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(sse_body(rx))
                .unwrap()
        }
    })
    .await;
    let dir = TempDir::new("sse-cancel");
    let (proxy, _state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    let mut client = Client::plain(proxy_addr).await;
    let resp = client
        .response(
            Method::GET,
            &format!("http://127.0.0.1:{}/ticks", origin.port()),
            None,
            "",
        )
        .await;
    let mut body = resp.into_body();
    let first = tokio::time::timeout(
        Duration::from_secs(3),
        std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)),
    )
    .await
    .unwrap();
    assert!(first.is_some());
    drop(body);
    drop(client);

    assert!(
        wait_until(Duration::from_secs(3), || counter.closed() == 1).await,
        "the server sees the disconnect"
    );
    assert!(
        wait_until(Duration::from_secs(3), || origin_saw_cancel
            .load(Ordering::SeqCst)
            == 1)
        .await
    );
    proxy.stop(None).await;
}

#[tokio::test]
async fn paused_capture_pass_through_also_reuses_the_connection() {
    let (origin, counter) = spawn_origin(echo_origin()).await;
    let dir = TempDir::new("paused");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();
    proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();

    let mut client = Client::plain(proxy_addr).await;
    for i in 0..3 {
        let (status, body) = client
            .send(
                Method::POST,
                &format!("http://127.0.0.1:{}/p{i}", origin.port()),
                None,
                "data",
            )
            .await;
        assert_eq!((status, body), (200, format!("POST /p{i}")));
    }
    assert_eq!(counter.opened(), 1);
    assert!(
        state.lock().records.is_empty(),
        "paused capture records nothing"
    );
    proxy.stop(None).await;
}

struct HttpsOrigin {
    addr: SocketAddr,
    ca_der: CertificateDer<'static>,
    counter: Arc<ConnCounter>,
}

async fn spawn_https_origin() -> HttpsOrigin {
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Reuse Test CA");
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_der = CertificateDer::from(ca_cert.der().to_vec());
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();
    let mut leaf_params = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "127.0.0.1");
    leaf_params.use_authority_key_identifier_extension = true;
    leaf_params
        .key_usages
        .push(KeyUsagePurpose::DigitalSignature);
    leaf_params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    let leaf_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).unwrap();
    let mut server_cfg =
        rustls::ServerConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(leaf.der().to_vec()), ca_der.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
            )
            .unwrap();
    server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(ConnCounter::default());
    let c = Arc::clone(&counter);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            c.opened.fetch_add(1, Ordering::SeqCst);
            let acc = acceptor.clone();
            let c2 = Arc::clone(&c);
            tokio::spawn(async move {
                if let Ok(tls) = acc.accept(tcp).await {
                    let svc = service_fn(|req: Request<Incoming>| async move {
                        let reply = format!("{:?} {}", req.version(), req.uri().path());
                        Ok::<_, std::io::Error>(Response::new(text(&reply)))
                    });
                    let _ = server_auto::Builder::new(TokioExecutor::new())
                        .serve_connection(TokioIo::new(tls), svc)
                        .await;
                }
                c2.closed.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    HttpsOrigin {
        addr,
        ca_der,
        counter,
    }
}

async fn mitm_client(proxy: &ProxyRuntime, proxy_addr: SocketAddr, authority: &str) -> Client {
    let mut stream = TcpStream::connect(proxy_addr).await.unwrap();
    stream
        .write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0, "EOF during CONNECT");
        buf.extend_from_slice(&tmp[..n]);
    }
    assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"));
    let mut roots = RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut std::io::Cursor::new(proxy.public_ca_pem().as_bytes())) {
        roots.add(cert.unwrap()).unwrap();
    }
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tls = TlsConnector::from(Arc::new(cfg))
        .connect(ServerName::try_from("127.0.0.1").unwrap(), stream)
        .await
        .unwrap();
    Client::connect(tls).await
}

#[tokio::test]
async fn https_inspection_reuses_upstream_tls_and_h2_connections_per_tunnel() {
    let origin = spawn_https_origin().await;
    let dir = TempDir::new("https");
    let (proxy, state) = make_proxy(&dir, vec![origin.ca_der.clone()]);
    let proxy_addr = proxy.start().await.unwrap();
    proxy
        .apply_settings_update(SettingsUpdate {
            tls_domains: Some(vec!["127.0.0.1".to_string()]),
            ..Default::default()
        })
        .await
        .unwrap();

    let authority = format!("127.0.0.1:{}", origin.addr.port());
    let mut tunnel = mitm_client(&proxy, proxy_addr, &authority).await;
    for i in 0..4 {
        let (status, body) = tunnel
            .send(Method::GET, &format!("/s{i}"), Some(&authority), "")
            .await;
        assert_eq!(status, 200);
        assert_eq!(
            body,
            format!("HTTP/2.0 /s{i}"),
            "upstream negotiated h2 through the pooled connection"
        );
    }
    assert_eq!(
        origin.counter.opened(),
        1,
        "one upstream TLS connection serves the whole tunnel"
    );

    let mut second = mitm_client(&proxy, proxy_addr, &authority).await;
    assert_eq!(
        second
            .send(Method::GET, "/other", Some(&authority), "")
            .await
            .0,
        200
    );
    assert_eq!(
        origin.counter.opened(),
        2,
        "a second tunnel gets its own upstream connection"
    );

    assert!(
        wait_until(Duration::from_secs(2), || state
            .lock()
            .records
            .values()
            .filter(|r| r.ssl_inspected == Some(true) && r.state == "complete")
            .count()
            == 5)
        .await
    );
    drop(tunnel);
    drop(second);
    assert!(
        wait_until(Duration::from_secs(3), || origin.counter.closed() == 2).await,
        "upstream TLS connections close with their tunnels"
    );
    proxy.stop(None).await;
}

#[tokio::test]
async fn network_change_dials_again_without_interrupting_a_response_in_progress() {
    let (chunks, chunks_rx) = mpsc::channel::<Bytes>(4);
    let stream = Arc::new(Mutex::new(Some(chunks_rx)));
    let (origin, counter) = spawn_origin(move |req: Request<Incoming>| {
        let body = if req.uri().path() == "/stream" {
            let rx = stream.lock().take().unwrap();
            let frames = futures_util::stream::unfold(rx, |mut rx| async move {
                let chunk = rx.recv().await?;
                Some((Ok::<_, std::io::Error>(Frame::data(chunk)), rx))
            });
            StreamBody::new(frames).boxed()
        } else {
            text("ok")
        };
        let response = Response::builder().header("content-type", "text/event-stream");
        std::future::ready(response.body(body).unwrap())
    })
    .await;
    let dir = TempDir::new("network-change");
    let (proxy, _state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();
    let url = |path: &str| format!("http://127.0.0.1:{}{path}", origin.port());

    let mut idle = Client::plain(proxy_addr).await;
    assert_eq!(idle.get(&url("/a")).await.0, 200);
    let mut busy = Client::plain(proxy_addr).await;
    chunks
        .send(Bytes::from_static(b"data: before\n\n"))
        .await
        .unwrap();
    let mut streaming = busy
        .response(Method::GET, &url("/stream"), None, "")
        .await
        .into_body();
    let first = streaming.frame().await.unwrap().unwrap();
    assert_eq!(first.into_data().unwrap(), "data: before\n\n");
    assert_eq!(counter.opened(), 2);

    proxy.network_changed();
    assert!(
        wait_until(Duration::from_secs(3), || counter.closed() == 1).await,
        "the idle upstream connection closes"
    );
    assert_eq!(idle.get(&url("/b")).await, (200, "ok".into()));
    assert_eq!(counter.opened(), 3, "the next request dials again");
    assert_eq!(idle.get(&url("/c")).await.0, 200);
    assert_eq!(counter.opened(), 3, "reuse works on the new network");

    chunks
        .send(Bytes::from_static(b"data: after\n\n"))
        .await
        .unwrap();
    drop(chunks);
    let rest = streaming.collect().await.unwrap().to_bytes();
    assert_eq!(
        rest, "data: after\n\n",
        "the response in progress is complete"
    );
    proxy.stop(None).await;
}

/// Origin that answers every connection's first request with `reply`, then echoes bytes back.
async fn spawn_raw_origin(reply: &'static str) -> (SocketAddr, Arc<ConnCounter>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(ConnCounter::default());
    let c = Arc::clone(&counter);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            c.opened.fetch_add(1, Ordering::SeqCst);
            let c2 = Arc::clone(&c);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                if !reply.is_empty() {
                    stream.write_all(reply.as_bytes()).await.unwrap();
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 || stream.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }
                c2.closed.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    (addr, counter)
}

/// Ask the proxy for a WebSocket and return the client socket with the response head.
async fn open_websocket(proxy: SocketAddr, origin: SocketAddr) -> (TcpStream, String) {
    let mut client = TcpStream::connect(proxy).await.unwrap();
    let request = format!(
        "GET http://{origin}/ws HTTP/1.1\r\nHost: {origin}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = tokio::time::timeout(Duration::from_secs(5), client.read(&mut byte))
            .await
            .expect("response head")
            .unwrap();
        assert_ne!(n, 0, "the proxy closed without answering");
        head.push(byte[0]);
    }
    (client, String::from_utf8(head).unwrap())
}

const WS_ACCEPT: &str = "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";

#[tokio::test]
async fn open_websockets_close_when_the_proxy_stops() {
    for paused in [false, true] {
        let (origin, counter) = spawn_raw_origin(WS_ACCEPT).await;
        let dir = TempDir::new("ws-stop");
        let (proxy, state) = make_proxy(&dir, vec![]);
        state.lock().settings.capture_paused = paused;
        let proxy_addr = proxy.start().await.unwrap();

        let (mut client, head) = open_websocket(proxy_addr, origin).await;
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        let mut buf = [0u8; 16];
        for message in [b"one", b"two"] {
            client.write_all(message).await.unwrap();
            let n = client.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], message);
        }

        proxy.stop(None).await;
        let end = tokio::time::timeout(Duration::from_secs(3), client.read(&mut buf))
            .await
            .expect("the WebSocket closes with the proxy");
        assert!(matches!(end, Ok(0) | Err(_)), "paused={paused}: {end:?}");
        assert!(wait_until(Duration::from_secs(3), || counter.closed() == 1).await);
    }
}

#[tokio::test]
async fn failed_websocket_upgrade_answers_bad_gateway() {
    // The server accepts the connection and hangs up instead of answering.
    let (origin, _counter) = spawn_raw_origin("").await;
    let dir = TempDir::new("ws-fail");
    let (proxy, state) = make_proxy(&dir, vec![]);
    let proxy_addr = proxy.start().await.unwrap();

    let (_client, head) = open_websocket(proxy_addr, origin).await;
    assert!(head.starts_with("HTTP/1.1 502"), "{head}");
    assert!(
        wait_until(Duration::from_secs(2), || state
            .lock()
            .records
            .values()
            .any(|r| r
                .error
                .as_deref()
                .is_some_and(|e| e.contains("WebSocket"))))
        .await,
        "the capture explains the failure"
    );
    proxy.stop(None).await;
}

#[tokio::test]
async fn starting_again_retries_a_port_that_was_taken_at_launch() {
    let other_app = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = other_app.local_addr().unwrap().port();
    let dir = TempDir::new("port-retry");
    let (proxy, state) = make_proxy(&dir, vec![]);
    state.lock().settings.proxy_port = port;
    let _ = proxy.start().await.unwrap_err();
    let start = || SettingsUpdate {
        proxy_enabled: Some(true),
        ..Default::default()
    };

    let err = proxy.apply_settings_update(start()).await.unwrap_err();
    assert!(err.to_string().contains(&port.to_string()), "{err}");
    assert!(!state.lock().proxy_error.is_empty());
    assert!(state.lock().settings.proxy_enabled);

    drop(other_app);
    proxy.apply_settings_update(start()).await.unwrap();
    assert!(proxy.is_running());
    assert_eq!(proxy.listen_addr().unwrap().port(), port);
    assert_eq!(state.lock().proxy_error, "");
    proxy.stop(None).await;
}
