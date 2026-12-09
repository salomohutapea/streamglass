use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use parking_lot::Mutex;
use streamglass_core::{
    BODIES_SUBDIR, BodySide, EngineState, MAX_PREVIEW, SettingsUpdate, resolve_spill_path,
};
use streamglass_proxy::{ProxyBoxBody, ProxyRuntime, SharedProxyState};
use tokio::net::{TcpListener, TcpStream};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "streamglass-proxy-spill-{label}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn boxed_bytes(b: Bytes) -> ProxyBoxBody {
    Full::new(b).map_err(|e| match e {}).boxed()
}

fn boxed_chunked(chunks: Vec<Bytes>) -> ProxyBoxBody {
    let stream = futures_util::stream::iter(
        chunks
            .into_iter()
            .map(|c| Ok::<Frame<Bytes>, std::io::Error>(Frame::data(c))),
    );
    StreamBody::new(stream).boxed()
}

async fn spawn_origin<F, Fut>(handler: F) -> SocketAddr
where
    F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Response<ProxyBoxBody>> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let handler = Arc::clone(&handler);
                    async move { Ok::<_, std::convert::Infallible>(handler(req).await) }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });
    addr
}

async fn send_via_proxy(
    proxy_addr: SocketAddr,
    method: Method,
    url: &str,
    headers: Vec<(&str, &str)>,
    body: Bytes,
) -> (u16, Bytes) {
    let stream = TcpStream::connect(proxy_addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder().method(method).uri(url);
    for (k, v) in headers {
        builder = builder.header(k, v);
    }
    let req = builder.body(boxed_bytes(body)).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status().as_u16();
    let collected = resp.into_body().collect().await.unwrap().to_bytes();
    (status, collected)
}

fn make_proxy(dir: &TempDir) -> (ProxyRuntime, SharedProxyState) {
    let mut engine = EngineState::open(&dir.0, 47821, None).unwrap();
    engine.settings.listen_host = "127.0.0.1".to_string();
    engine.settings.proxy_port = 0;
    engine.settings.proxy_enabled = true;
    let state = Arc::new(Mutex::new(engine));
    let proxy = ProxyRuntime::try_new(Arc::clone(&state), dir.0.join("mitmproxy")).unwrap();
    (proxy, state)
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

fn build_large_json(target_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(target_bytes + 64);
    out.extend_from_slice(br#"{"service":"api.example.com","rows":["#);
    let mut idx = 0u64;
    while out.len() < target_bytes.saturating_sub(64) {
        if idx > 0 {
            out.push(b',');
        }
        let item = format!(
            "{{\"id\":{idx},\"payload\":\"{}\"}}",
            "0123456789abcdef".repeat(32)
        );
        out.extend_from_slice(item.as_bytes());
        idx += 1;
    }
    out.extend_from_slice(b"]}");
    out
}

#[tokio::test]
async fn chunked_40mib_identity_and_gzip_spill_and_delete_cleanup() {
    let plain_json = Arc::new(build_large_json(40 * 1024 * 1024));
    assert!(plain_json.len() >= 40 * 1024 * 1024);

    // Build a >8 MiB gzipped payload (~10 MiB compressed, ~10+ MiB decoded using varied bytes + JSON).
    let gzip_decoded_json = Arc::new(build_large_json(12 * 1024 * 1024));
    let gzip_wire = Arc::new({
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&gzip_decoded_json).unwrap();
        enc.finish().unwrap()
    });
    // Also build a >8 MiB gzipped payload on the wire (random-like payload inside JSON so it's >9 MiB compressed).
    let huge_gzip_plain = Arc::new({
        let mut raw = Vec::with_capacity(11 * 1024 * 1024);
        raw.extend_from_slice(br#"{"kind":"streamed-gzip","data":""#);
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        while raw.len() < 11 * 1024 * 1024 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            raw.push(alphabet[(x as usize) & 63]);
        }
        raw.extend_from_slice(br#""}"#);
        raw
    });
    let huge_gzip_wire = Arc::new({
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&huge_gzip_plain).unwrap();
        enc.finish().unwrap()
    });
    assert!(
        huge_gzip_wire.len() > 8 * 1024 * 1024,
        "wire gzip must exceed 8 MiB to exercise streamed gzip spill"
    );

    let plain_for_srv = Arc::clone(&plain_json);
    let gz_small_for_srv = Arc::clone(&gzip_wire);
    let gz_huge_for_srv = Arc::clone(&huge_gzip_wire);

    let origin = spawn_origin(move |req| {
        let path = req.uri().path().to_string();
        let plain = Arc::clone(&plain_for_srv);
        let gz_small = Arc::clone(&gz_small_for_srv);
        let gz_huge = Arc::clone(&gz_huge_for_srv);
        async move {
            match path.as_str() {
                "/chunked-40m" => {
                    let chunks: Vec<Bytes> = plain
                        .chunks(256 * 1024)
                        .map(Bytes::copy_from_slice)
                        .collect();
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .body(boxed_chunked(chunks))
                        .unwrap()
                }
                "/gzip-streamed" => {
                    let chunks: Vec<Bytes> = gz_huge
                        .chunks(256 * 1024)
                        .map(Bytes::copy_from_slice)
                        .collect();
                    Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "application/json")
                        .header("content-encoding", "gzip")
                        .body(boxed_chunked(chunks))
                        .unwrap()
                }
                "/gzip-small-wire-large-decoded" => Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .header("content-encoding", "gzip")
                    .body(boxed_bytes(Bytes::from(gz_small.as_ref().clone())))
                    .unwrap(),
                _ => Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(boxed_bytes(Bytes::new()))
                    .unwrap(),
            }
        }
    })
    .await;

    let dir = TempDir::new("40m");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.unwrap();

    // 1) 40 MiB chunked identity response
    let url = format!("http://127.0.0.1:{}/chunked-40m", origin.port());
    let (status, got) = send_via_proxy(proxy_addr, Method::GET, &url, vec![], Bytes::new()).await;
    assert_eq!(status, 200);
    assert_eq!(got.len(), plain_json.len());
    assert_eq!(got.as_ref(), plain_json.as_slice());

    assert!(
        wait_until(Duration::from_secs(5), || {
            state
                .lock()
                .records
                .values()
                .any(|r| r.url.ends_with("/chunked-40m") && r.state == "complete")
        })
        .await
    );

    let rec_id = {
        let st = state.lock();
        let rec = st
            .records
            .values()
            .find(|r| r.url.ends_with("/chunked-40m"))
            .unwrap();
        assert_eq!(rec.capture_warning, None);
        let resp = rec.response.as_ref().unwrap();
        assert_eq!(resp.body_unavailable, None);
        assert_eq!(resp.body_stored, Some(true));
        let rel = resp.body_file.as_deref().expect("bodyFile set");
        assert!(
            resp.body.is_empty(),
            "body must stay lazy-loaded, not inline"
        );
        assert_eq!(resp.body_preview_bytes, Some(MAX_PREVIEW as u64));
        assert_eq!(resp.encoded_size, Some(plain_json.len() as u64));
        assert_eq!(resp.size, Some(plain_json.len() as u64));

        // Spill file on disk equals exact wire bytes.
        let disk_path = resolve_spill_path(st.bodies_dir(), rel).unwrap();
        let disk_bytes = std::fs::read(&disk_path).unwrap();
        assert_eq!(disk_bytes, *plain_json);

        // `load_full_body` returns exact decoded bytes.
        let decoded = st.load_full_body(&rec.id, BodySide::Response).unwrap();
        assert_eq!(decoded.as_ref(), plain_json.as_slice());
        (rec.id.clone(), disk_path)
    };

    // Deleting the capture removes its spill file.
    state.lock().delete_records(Some(&rec_id.0), None).unwrap();
    assert!(
        !rec_id.1.exists(),
        "spill file must be deleted with capture"
    );

    // 2) >8 MiB wire gzipped chunked response -> wire bytes on disk, decoded preview & load_full_body
    let url_gz = format!("http://127.0.0.1:{}/gzip-streamed", origin.port());
    let (status, got_gz) =
        send_via_proxy(proxy_addr, Method::GET, &url_gz, vec![], Bytes::new()).await;
    assert_eq!(status, 200);
    assert_eq!(got_gz.as_ref(), huge_gzip_wire.as_slice());

    assert!(
        wait_until(Duration::from_secs(5), || {
            state
                .lock()
                .records
                .values()
                .any(|r| r.url.ends_with("/gzip-streamed") && r.state == "complete")
        })
        .await
    );
    {
        let st = state.lock();
        let rec = st
            .records
            .values()
            .find(|r| r.url.ends_with("/gzip-streamed"))
            .unwrap();
        assert_eq!(rec.capture_warning, None);
        let resp = rec.response.as_ref().unwrap();
        assert_eq!(resp.body_stored, Some(true));
        assert_eq!(resp.body_unavailable, None);
        assert!(
            resp.body_preview
                .as_deref()
                .unwrap_or("")
                .starts_with("{\"kind\":\"streamed-gzip\""),
            "gzip preview should be decoded UTF-8 text"
        );
        let disk_path =
            resolve_spill_path(st.bodies_dir(), resp.body_file.as_deref().unwrap()).unwrap();
        assert_eq!(std::fs::read(&disk_path).unwrap(), *huge_gzip_wire);
        let decoded = st.load_full_body(&rec.id, BodySide::Response).unwrap();
        assert_eq!(decoded.as_ref(), huge_gzip_plain.as_slice());
    }

    // 3) Small wire gzip (<8 MiB) that decodes >8 MiB (12 MiB) -> also spilled, zero loss!
    let url_gz_small = format!(
        "http://127.0.0.1:{}/gzip-small-wire-large-decoded",
        origin.port()
    );
    let (status, got_gz_s) =
        send_via_proxy(proxy_addr, Method::GET, &url_gz_small, vec![], Bytes::new()).await;
    assert_eq!(status, 200);
    assert_eq!(got_gz_s.as_ref(), gzip_wire.as_slice());
    assert!(
        wait_until(Duration::from_secs(5), || {
            state
                .lock()
                .records
                .values()
                .any(|r| r.url.ends_with("/gzip-small-wire-large-decoded") && r.state == "complete")
        })
        .await
    );
    {
        let st = state.lock();
        let rec = st
            .records
            .values()
            .find(|r| r.url.ends_with("/gzip-small-wire-large-decoded"))
            .unwrap();
        let resp = rec.response.as_ref().unwrap();
        assert_eq!(resp.body_stored, Some(true));
        assert_eq!(resp.body_unavailable, None);
        let decoded = st.load_full_body(&rec.id, BodySide::Response).unwrap();
        assert_eq!(decoded.as_ref(), gzip_decoded_json.as_slice());
    }

    proxy.stop(None).await;
}

#[tokio::test]
async fn large_upload_over_8mib_spills_to_disk_and_paused_writes_nothing() {
    let received = Arc::new(Mutex::new(Vec::<u8>::new()));
    let received_srv = Arc::clone(&received);
    let origin = spawn_origin(move |req| {
        let received = Arc::clone(&received_srv);
        async move {
            let bytes = req.into_body().collect().await.unwrap().to_bytes();
            *received.lock() = bytes.to_vec();
            Response::builder()
                .status(StatusCode::OK)
                .body(boxed_bytes(Bytes::from_static(b"ok")))
                .unwrap()
        }
    })
    .await;

    let dir = TempDir::new("upload");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.unwrap();

    let upload_payload = build_large_json(10 * 1024 * 1024);
    let url = format!("http://127.0.0.1:{}/upload", origin.port());
    let (status, _) = send_via_proxy(
        proxy_addr,
        Method::POST,
        &url,
        vec![("content-type", "application/json")],
        Bytes::from(upload_payload.clone()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(*received.lock(), upload_payload);

    assert!(
        wait_until(Duration::from_secs(5), || {
            state.lock().records.values().any(|r| {
                r.state == "complete"
                    && r.request.as_ref().and_then(|m| m.body_stored) == Some(true)
            })
        })
        .await
    );
    {
        let st = state.lock();
        let rec = st.records.values().next().unwrap();
        let req_msg = rec.request.as_ref().unwrap();
        assert_eq!(req_msg.body_unavailable, None);
        assert_eq!(req_msg.body_stored, Some(true));
        let loaded = st.load_full_body(&rec.id, BodySide::Request).unwrap();
        assert_eq!(loaded.as_ref(), upload_payload.as_slice());
    }

    // Paused capture must NOT retain or write any spill file.
    state.lock().discard_captures().unwrap();
    state
        .lock()
        .update_settings(
            SettingsUpdate {
                capture_paused: Some(true),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    let (status, _) = send_via_proxy(
        proxy_addr,
        Method::POST,
        &url,
        vec![("content-type", "application/json")],
        Bytes::from(upload_payload.clone()),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(*received.lock(), upload_payload);
    assert!(state.lock().records.is_empty());
    let bodies_dir = dir.0.join(BODIES_SUBDIR);
    let spill_count = std::fs::read_dir(&bodies_dir)
        .map(|rd| rd.flatten().filter(|e| e.path().is_file()).count())
        .unwrap_or(0);
    assert_eq!(spill_count, 0, "paused capture must write zero spill files");

    proxy.stop(None).await;
}

#[tokio::test]
async fn spill_forwarding_throughput_does_not_stall_behind_disk_writer() {
    let payload = Arc::new(vec![b'X'; 40 * 1024 * 1024]);
    let srv_payload = Arc::clone(&payload);
    let origin = spawn_origin(move |_req| {
        let data = Arc::clone(&srv_payload);
        async move {
            let chunks: Vec<Bytes> = data
                .chunks(256 * 1024)
                .map(Bytes::copy_from_slice)
                .collect();
            Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/octet-stream")
                .body(boxed_chunked(chunks))
                .unwrap()
        }
    })
    .await;

    let dir = TempDir::new("throughput");
    let (proxy, state) = make_proxy(&dir);
    let proxy_addr = proxy.start().await.unwrap();
    let url = format!("http://127.0.0.1:{}/bench", origin.port());

    // Warm up allocator / connection path.
    state
        .lock()
        .update_settings(
            SettingsUpdate {
                capture_paused: Some(true),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    let _ = send_via_proxy(proxy_addr, Method::GET, &url, vec![], Bytes::new()).await;

    // Baseline: paused (no spill).
    let t0 = Instant::now();
    let (status_base, got_base) =
        send_via_proxy(proxy_addr, Method::GET, &url, vec![], Bytes::new()).await;
    let base_dur = t0.elapsed();
    assert_eq!(status_base, 200);
    assert_eq!(got_base.len(), payload.len());

    // Active capture with non-blocking spill-to-disk.
    state
        .lock()
        .update_settings(
            SettingsUpdate {
                capture_paused: Some(false),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    let t1 = Instant::now();
    let (status_spill, got_spill) =
        send_via_proxy(proxy_addr, Method::GET, &url, vec![], Bytes::new()).await;
    let spill_dur = t1.elapsed();
    assert_eq!(status_spill, 200);
    assert_eq!(got_spill.len(), payload.len());

    let mb = payload.len() as f64 / (1024.0 * 1024.0);
    eprintln!(
        "[spill throughput] 40 MiB: baseline={:.1} ms ({:.0} MiB/s), spill={:.1} ms ({:.0} MiB/s)",
        base_dur.as_secs_f64() * 1000.0,
        mb / base_dur.as_secs_f64().max(1e-6),
        spill_dur.as_secs_f64() * 1000.0,
        mb / spill_dur.as_secs_f64().max(1e-6),
    );
    // Sanity bound: forwarding 40 MiB with async spill should remain well under 5 seconds even on
    // debug builds (never blocked waiting per-chunk on disk sync).
    assert!(
        spill_dur < Duration::from_secs(5),
        "spill forwarding took unexpectedly long: {spill_dur:?}"
    );

    proxy.stop(None).await;
}
