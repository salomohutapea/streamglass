//! Synthetic performance benchmark & parity verification suite for Streamglass Rust.
//!
//! Replicates the synthetic workloads from `docs/PERFORMANCE_AUDIT.md` and
//! `scripts/perf-baseline.mjs` against `EngineState`, `RealEngineBridge`,
//! `ProxyRuntime`, `RecordWriteQueue`, and the `streamglass --headless` binary:
//!
//! 1. **Workload 1**: 5,000 captures search latency (cold & warm cached search p50/p95 ms,
//!    plus compound AND/OR search without 1-entry cache thrash).
//! 2. **Workload 2**: 1,500-event live SSE burst proxied through `ProxyRuntime` +
//!    `RecordWriteQueue` async write-behind SQLite commits + incremental
//!    `compact=1&afterEvent=N` reads (throughput, per-event commit time, recovery latency).
//! 3. **Workload 3**: 8 MiB JSON body capture & `RealEngineBridge::get_record_detail` +
//!    streaming preview bounding (open latency and zero truncation of forwarded bytes).
//! 4. **Workload 4**: Cold headless startup + ready latency of `streamglass --headless`
//!    and RSS memory (`ps -o rss= -p <pid>`).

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
use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_app::{AppRuntime, AppRuntimeOptions, RealEngineBridge};
use streamglass_core::{
    ApplicationInfo, CaptureRecord, HttpMessage, LARGE_BODY_PREVIEW_LIMIT, MAX_BODY,
    MAX_INSPECTED_RECORDS, SearchCondition, SettingsUpdate, SseDiagnostics, SseEvent,
};
use streamglass_platform::runner::CommandOutput;
use streamglass_platform::runner::testing::MockCommandRunner;
use streamglass_proxy::{ProxyEvent, RecordWriteQueue, SharedProxyState};
use streamglass_ui::bridge::SearchRequest;
use streamglass_ui::bridge::prelude::*;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

type BoxBody = http_body_util::combinators::BoxBody<Bytes, std::io::Error>;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-perf-{label}-{}", Uuid::new_v4()));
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
                panic!("child did not exit cleanly within {timeout:?} (killed: {status})");
            }
            std::thread::sleep(Duration::from_millis(10));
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

#[derive(Debug, Clone)]
struct LatencyStats {
    count: usize,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    mean_ms: f64,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((p * sorted.len() as f64).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[idx]
}

fn summarize_ms(samples: &[f64]) -> LatencyStats {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let sum: f64 = sorted.iter().sum();
    let count = sorted.len();
    LatencyStats {
        count,
        p50_ms: percentile(&sorted, 0.50),
        p95_ms: percentile(&sorted, 0.95),
        max_ms: *sorted.last().unwrap_or(&0.0),
        mean_ms: if count > 0 { sum / count as f64 } else { 0.0 },
    }
}

fn start_test_runtime(data_dir: PathBuf) -> AppRuntime {
    let mock_runner = MockCommandRunner::from_sync(|_prog, _args, _env| Ok(CommandOutput::ok("")));
    let opts = AppRuntimeOptions {
        headless: true,
        data_dir: Some(data_dir),
        proxy_port: Some(0),
        api_port: Some(0),
        mcp_port: Some(0),
        enable_mcp: false,
        acquire_instance_lock: false,
        disable_update_check: true,
        disable_power_monitor: true,
        command_runner: Some(Arc::new(mock_runner)),
    };
    AppRuntime::start(opts).expect("start AppRuntime")
}

/// Deterministic 32x32 synthetic RGBA PNG data URL matching `scripts/perf-baseline.mjs` `iconPng(seed)`.
fn synthetic_icon_png(seed: u32) -> String {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    fn adler32(data: &[u8]) -> u32 {
        const MOD: u32 = 65521;
        let (mut s1, mut s2) = (1u32, 0u32);
        for &b in data {
            s1 = (s1 + u32::from(b)) % MOD;
            s2 = (s2 + s1) % MOD;
        }
        (s2 << 16) | s1
    }

    fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let mut raw = vec![0u8; 32 * (32 * 4 + 1)];
    let mut state = seed;
    for y in 0..32usize {
        let row_start = y * (32 * 4 + 1);
        raw[row_start] = 0; // filter None
        for x in 0..32 * 4 {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345) & 0x7fff_ffff;
            raw[row_start + 1 + x] = if x % 4 == 3 {
                255
            } else {
                ((state >> 16) & 0xff) as u8
            };
        }
    }

    // Stored zlib block (header 0x78 0x01 + 1 stored DEFLATE block <= 65535 bytes + Adler32).
    let raw_len = raw.len() as u16;
    let mut zlib = Vec::with_capacity(raw.len() + 11);
    zlib.extend_from_slice(&[0x78, 0x01, 0x01]);
    zlib.extend_from_slice(&raw_len.to_le_bytes());
    zlib.extend_from_slice(&(!raw_len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&32u32.to_be_bytes());
    ihdr.extend_from_slice(&32u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);

    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png)
    )
}

fn build_5000_synthetic_records() -> Vec<CaptureRecord> {
    let apps: Vec<ApplicationInfo> = (1..=3u32)
        .map(|n| ApplicationInfo {
            id: Some(format!("bundle:test.app{n}")),
            name: Some(format!("Test App {n}")),
            kind: Some("application".to_string()),
            pid: Some(4000 + n),
            bundle_id: Some(format!("test.app{n}")),
            platform: Some("macos".to_string()),
            icon: Some(synthetic_icon_png(n)),
            ..Default::default()
        })
        .collect();

    let base_items: Vec<Value> = (0..12)
        .map(|i| {
            json!({
                "id": i,
                "name": format!("item-{i}"),
                "price": i as f64 * 10.5,
                "tags": ["alpha", "beta"],
            })
        })
        .collect();
    let std_body = serde_json::to_string(&json!({ "items": base_items })).unwrap();
    let needle_body = serde_json::to_string(&json!({
        "needle": "perf-needle",
        "items": base_items,
    }))
    .unwrap();
    let event_pad = "x".repeat(200);

    let mut records = Vec::with_capacity(MAX_INSPECTED_RECORDS);
    for i in 0..MAX_INSPECTED_RECORDS {
        let sse = i % 20 == 0;
        let started_at = 1_792_123_200.0 + i as f64;
        let host = format!("api{}.example.test", i % 7);
        let url = format!(
            "https://{host}/v1/{}/{i}?page={}",
            if sse { "stream" } else { "items" },
            i % 5
        );
        let events: Vec<SseEvent> = if sse {
            (0..200u64)
                .map(|n| {
                    let data = format!(r#"{{"token":"tok-{n}","pad":"{event_pad}"}}"#);
                    let raw = format!("data: {data}\n\n");
                    SseEvent {
                        event: Some("message".to_string()),
                        data: Some(data),
                        id: None,
                        retry: None,
                        raw: Some(raw),
                        raw_base64: None,
                        dispatch: Some(true),
                        sequence: n + 1,
                        received_at: Some(started_at + (n as f64) / 50.0),
                        gap_ms: Some(20.0),
                        forwarded: Some(true),
                        forwarded_at: None,
                        processed_at: None,
                        timing_deferred: None,
                        extra: Default::default(),
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        let resp_body = if sse {
            String::new()
        } else if i % 50 == 1 {
            needle_body.clone()
        } else {
            std_body.clone()
        };

        records.push(CaptureRecord {
            id: format!("seed-{i}"),
            kind: "request".to_string(),
            is_encrypted: Some(true),
            ssl_inspected: Some(true),
            host: Some(host),
            port: Some(443),
            url: url.clone(),
            method: if sse { "POST" } else { "GET" }.to_string(),
            status_code: Some(200),
            device: "127.0.0.1".to_string(),
            started_at,
            ended_at: Some(started_at + 0.2),
            duration_ms: Some(200.0),
            state: "complete".to_string(),
            event_count: events.len() as u64,
            events,
            application: Some(apps[i % 3].clone()),
            client_is_local: Some(true),
            is_sse: Some(sse),
            request: Some(HttpMessage {
                method: Some(if sse { "POST" } else { "GET" }.to_string()),
                url: Some(url),
                headers: vec![
                    (
                        "accept".to_string(),
                        if sse {
                            "text/event-stream"
                        } else {
                            "application/json"
                        }
                        .to_string(),
                    ),
                    ("user-agent".to_string(), "perf-baseline".to_string()),
                ],
                ..Default::default()
            }),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![(
                    "content-type".to_string(),
                    if sse {
                        "text/event-stream"
                    } else {
                        "application/json"
                    }
                    .to_string(),
                )],
                body: resp_body,
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    records
}

fn full_body(bytes: impl Into<Bytes>) -> BoxBody {
    Full::new(bytes.into())
        .map_err(|never| match never {})
        .boxed()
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

/// Build synthetic JSON payload matching `perf-baseline.mjs`'s `largeBodyRecord`, sized to `target_bytes`.
fn build_synthetic_json_body(target_bytes: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(target_bytes + 512);
    buf.extend_from_slice(br#"{"items":["#);
    let mut i = 0usize;
    while buf.len() + 256 < target_bytes {
        if i > 0 {
            buf.push(b',');
        }
        let item = format!(
            r#"{{"id":{i},"sku":"SKU-{i:08}","name":"Synthetic product {i}","price":{:.2},"tags":["alpha","beta","gamma"],"stock":{{"warehouse":"W{}","count":{}}}}}"#,
            i as f64 * 1.37,
            i % 9,
            i % 500
        );
        buf.extend_from_slice(item.as_bytes());
        i += 1;
    }
    // Pad the final item cleanly so total length hits or slightly exceeds `target_bytes`.
    let remaining = target_bytes.saturating_sub(buf.len() + 30);
    let pad = "p".repeat(remaining);
    if i > 0 {
        buf.push(b',');
    }
    buf.extend_from_slice(format!(r#"{{"id":{i},"pad":"{pad}"}}"#).as_bytes());
    buf.extend_from_slice(br#"]}"#);
    buf
}

async fn send_via_proxy_streaming(
    proxy_addr: SocketAddr,
    target_url: &str,
) -> (StatusCode, Vec<u8>, usize, Duration) {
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

    let start = Instant::now();
    let resp = sender.send_request(req).await.expect("send via proxy");
    let status = resp.status();
    let mut body = resp.into_body();
    let mut collected = Vec::new();
    let mut frame_count = 0usize;
    while let Some(next) = body.frame().await {
        let frame = next.expect("read proxy response frame");
        if let Ok(data) = frame.into_data() {
            frame_count += 1;
            collected.extend_from_slice(&data);
        }
    }
    let elapsed = start.elapsed();
    (status, collected, frame_count, elapsed)
}

async fn http_call(
    addr: SocketAddr,
    method: Method,
    path_and_query: &str,
    headers: &[(&str, &str)],
    body: Option<Bytes>,
) -> (StatusCode, Bytes) {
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
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect http response")
        .to_bytes();
    (status, bytes)
}

// ============================================================================
// Workload 1: 5,000 captures search latency (cold, warm LRU, compound AND/OR)
// ============================================================================

#[test]
fn perf_workload_1_search_5000_captures() {
    let dir = TempDir::new("w1-search-5k");
    let runtime = start_test_runtime(dir.path.clone());
    let bridge = RealEngineBridge::new(runtime.clone());

    bridge
        .settings_update(SettingsUpdate {
            tls_domains: Some(vec!["*.example.test".to_string()]),
            ..Default::default()
        })
        .expect("enable *.example.test tls_domains");

    let records = build_5000_synthetic_records();
    let seed_start = Instant::now();
    {
        let mut guard = runtime.state().lock();
        for rec in records {
            guard.save_record(rec).expect("seed capture record");
        }
    }
    let seed_ms = seed_start.elapsed().as_secs_f64() * 1000.0;

    let snap_start = Instant::now();
    let snap = bridge.snapshot().expect("snapshot 5000 records");
    let snapshot_cold_ms = snap_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        snap.records.len(),
        5000,
        "expected all 5000 inspected captures retained"
    );

    let state_delta_ms = {
        let mut guard = runtime.state().lock();
        let _ = guard.state_json(None).expect("warm state_json cache");
        let rev = guard.revision;
        let inst = guard.instance.clone();
        let since = format!("{inst}:{rev}");
        let t0 = Instant::now();
        let (_, body) = guard.state_json(Some(&since)).expect("delta state_json");
        assert!(body.contains(r#""delta":true"#));
        t0.elapsed().as_secs_f64() * 1000.0
    };

    // 20 distinct queries across scopes/modes (fits inside SearchCache capacity=32).
    let queries: Vec<(&str, &str, &str)> = vec![
        ("url", "contains", "api0.example.test"),
        ("url", "contains", "api3.example.test"),
        ("url", "starts_with", "https://api2"),
        ("url", "ends_with", "page=4"),
        ("url", "wildcard", "*api5.example.test/v1/stream/*"),
        ("request", "contains", "perf-baseline"),
        ("request", "contains", "text/event-stream"),
        ("request", "not_contains", "nonexistent-request-token"),
        ("response", "contains", "perf-needle"),
        ("response", "contains", "item-7"),
        ("response", "contains", "item-11"),
        ("response", "contains", "alpha"),
        ("response", "not_contains", "absent-needle-xyz"),
        ("event", "contains", "tok-0"),
        ("event", "contains", "tok-42"),
        ("event", "contains", "tok-99"),
        ("event", "contains", "tok-150"),
        ("event", "contains", "tok-199"),
        ("url", "contains", "/v1/items/2500"),
        ("response", "contains", "115.5"),
    ];

    let mut cold_samples = Vec::with_capacity(queries.len());
    let mut expected_counts = Vec::with_capacity(queries.len());
    for &(scope, mode, query) in &queries {
        let t0 = Instant::now();
        let res = bridge
            .search(SearchRequest {
                scope: scope.to_string(),
                mode: mode.to_string(),
                query: query.to_string(),
                conditions: Vec::new(),
            })
            .expect("cold search");
        cold_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        expected_counts.push(res.ids.len());
    }

    // Warm pass: interleaved queries staying hot in the 32-entry LRU cache.
    let mut warm_samples = Vec::with_capacity(queries.len() * 2);
    for pass in 0..2 {
        for (idx, &(scope, mode, query)) in queries.iter().enumerate() {
            let order_idx = if pass == 0 {
                queries.len() - 1 - idx
            } else {
                idx
            };
            let (s, m, q) = queries[order_idx];
            let t0 = Instant::now();
            let res = bridge
                .search(SearchRequest {
                    scope: s.to_string(),
                    mode: m.to_string(),
                    query: q.to_string(),
                    conditions: Vec::new(),
                })
                .expect("warm search");
            warm_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(res.ids.len(), expected_counts[order_idx]);
            let _ = (scope, mode, query);
        }
    }

    // Compound AND/OR search without 1-entry cache thrash.
    let compound_a = SearchRequest {
        scope: "response".to_string(),
        mode: "contains".to_string(),
        query: "item-7".to_string(),
        conditions: vec![
            SearchCondition {
                joiner: "and".to_string(),
                scope: "url".to_string(),
                mode: "contains".to_string(),
                filter: "api3.example.test".to_string(),
            },
            SearchCondition {
                joiner: "or".to_string(),
                scope: "event".to_string(),
                mode: "contains".to_string(),
                filter: "tok-42".to_string(),
            },
            SearchCondition {
                joiner: "and".to_string(),
                scope: "request_headers".to_string(),
                mode: "contains".to_string(),
                filter: "perf-baseline".to_string(),
            },
        ],
    };
    let compound_b = SearchRequest {
        scope: "response".to_string(),
        mode: "contains".to_string(),
        query: "perf-needle".to_string(),
        conditions: vec![
            SearchCondition {
                joiner: "and".to_string(),
                scope: "url".to_string(),
                mode: "starts_with".to_string(),
                filter: "https://api0".to_string(),
            },
            SearchCondition {
                joiner: "or".to_string(),
                scope: "event".to_string(),
                mode: "contains".to_string(),
                filter: "tok-99".to_string(),
            },
            SearchCondition {
                joiner: "and".to_string(),
                scope: "url".to_string(),
                mode: "contains".to_string(),
                filter: "page=2".to_string(),
            },
        ],
    };

    let t_ca = Instant::now();
    let res_ca = bridge.search(compound_a.clone()).expect("cold compound A");
    let compound_cold_a_ms = t_ca.elapsed().as_secs_f64() * 1000.0;

    let t_cb = Instant::now();
    let res_cb = bridge.search(compound_b.clone()).expect("cold compound B");
    let compound_cold_b_ms = t_cb.elapsed().as_secs_f64() * 1000.0;

    assert!(!res_ca.ids.is_empty(), "compound A must match records");
    assert!(!res_cb.ids.is_empty(), "compound B must match records");

    // Alternate A/B 20 times: a 1-entry cache would thrash every call.
    let mut compound_warm_samples = Vec::with_capacity(40);
    for _ in 0..20 {
        let t0 = Instant::now();
        let a = bridge.search(compound_a.clone()).expect("warm compound A");
        compound_warm_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(a.ids, res_ca.ids);

        let t1 = Instant::now();
        let b = bridge.search(compound_b.clone()).expect("warm compound B");
        compound_warm_samples.push(t1.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(b.ids, res_cb.ids);
    }

    let cold_stats = summarize_ms(&cold_samples);
    let warm_stats = summarize_ms(&warm_samples);
    let compound_warm_stats = summarize_ms(&compound_warm_samples);

    println!(
        "\n[PERF WORKLOAD 1] 5,000 captures search & state (seed={seed_ms:.2} ms, cold_snapshot={snapshot_cold_ms:.2} ms, state_delta={state_delta_ms:.3} ms)"
    );
    println!(
        "  Cold search (n={}): p50={:.2} ms, p95={:.2} ms, max={:.2} ms, mean={:.2} ms",
        cold_stats.count,
        cold_stats.p50_ms,
        cold_stats.p95_ms,
        cold_stats.max_ms,
        cold_stats.mean_ms
    );
    println!(
        "  Warm LRU search (n={}): p50={:.3} ms, p95={:.3} ms, max={:.3} ms, mean={:.3} ms",
        warm_stats.count,
        warm_stats.p50_ms,
        warm_stats.p95_ms,
        warm_stats.max_ms,
        warm_stats.mean_ms
    );
    println!(
        "  Compound AND/OR cold=(A:{compound_cold_a_ms:.2} ms [{} hits], B:{compound_cold_b_ms:.2} ms [{} hits]) | alternating warm (n={}): p50={:.3} ms, p95={:.3} ms, max={:.3} ms",
        res_ca.ids.len(),
        res_cb.ids.len(),
        compound_warm_stats.count,
        compound_warm_stats.p50_ms,
        compound_warm_stats.p95_ms,
        compound_warm_stats.max_ms
    );

    assert!(
        cold_stats.p95_ms < 2_500.0,
        "5,000-capture cold search p95 too slow: {:.2} ms",
        cold_stats.p95_ms
    );
    assert!(
        warm_stats.p95_ms < 25.0,
        "warm cached search p95 too slow (cache thrash?): {:.3} ms",
        warm_stats.p95_ms
    );
    assert!(
        compound_warm_stats.p95_ms < 50.0,
        "alternating compound search p95 too slow (1-entry thrash?): {:.3} ms",
        compound_warm_stats.p95_ms
    );

    runtime.shutdown();
}

// ============================================================================
// Workload 2: 1,500-event live SSE burst + RecordWriteQueue + compact/afterEvent
// ============================================================================

#[test]
fn perf_workload_2_sse_burst_1500_events() {
    let dir = TempDir::new("w2-sse-1500");
    let runtime = start_test_runtime(dir.path.clone());
    let bridge = RealEngineBridge::new(runtime.clone());
    let proxy_addr = runtime.proxy_addr().expect("proxy bound");
    let api_addr = runtime.api_addr();
    let api_token = runtime.api_token().to_string();

    const EVENT_COUNT: usize = 1500;
    let pad = "y".repeat(260);
    let expected_event_len = format!(r#"data: {{"n":0,"pad":"{pad}"}}"#).len();
    assert!(expected_event_len > 250);

    let (upstream_addr, stream_done_tx) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind sse upstream");
        let addr = listener.local_addr().expect("upstream local_addr");
        let (done_tx, _done_rx) = mpsc::channel::<()>(1);
        let pad_clone = pad.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let pad_req = pad_clone.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |_req: Request<Incoming>| {
                        let pad_body = pad_req.clone();
                        async move {
                            let (tx, rx) =
                                mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(128);
                            tokio::spawn(async move {
                                for idx in 0..EVENT_COUNT {
                                    let frame =
                                        format!("data: {{\"n\":{idx},\"pad\":\"{pad_body}\"}}\n\n");
                                    if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                                        break;
                                    }
                                }
                            });
                            let body = ReceiverFrameStream { rx }.boxed();
                            Ok::<_, std::io::Error>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("Content-Type", "text/event-stream")
                                    .header("Cache-Control", "no-cache")
                                    .body(body)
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
        (addr, done_tx)
    });
    let _keep_tx = stream_done_tx;

    let target_url = format!("http://{upstream_addr}/stream?count={EVENT_COUNT}");
    let (status, received_bytes, _chunk_frames, stream_elapsed) =
        runtime.block_on(send_via_proxy_streaming(proxy_addr, &target_url));
    assert_eq!(status, StatusCode::OK);
    let received_text = String::from_utf8(received_bytes).expect("valid utf8 SSE bytes");
    let frame_count = received_text.matches("\n\n").count();
    assert_eq!(
        frame_count, EVENT_COUNT,
        "expected all 1500 SSE frames forwarded"
    );

    let recovery_start = Instant::now();
    let record_id = loop {
        let snap = bridge.snapshot().expect("snapshot");
        if let Some(row) = snap.records.iter().find(|r| r.url == target_url)
            && row.state == "complete"
            && row.event_count == EVENT_COUNT as u64
        {
            break row.id.clone();
        }
        assert!(
            recovery_start.elapsed() < Duration::from_secs(10),
            "timed out waiting for RecordWriteQueue to finalize 1500 SSE events"
        );
        std::thread::sleep(Duration::from_millis(2));
    };
    let recovery_ms = recovery_start.elapsed().as_secs_f64() * 1000.0;
    let total_e2e_ms = stream_elapsed.as_secs_f64() * 1000.0 + recovery_ms;
    let throughput_eps = EVENT_COUNT as f64 / stream_elapsed.as_secs_f64().max(1e-6);

    // Verify SQLite `events` table on disk has all 1,500 committed rows.
    let db_event_rows: usize = {
        let mut guard = runtime.state().lock();
        let tracked = guard
            .event_rows
            .get(&record_id)
            .map(|(c, _)| *c)
            .unwrap_or(0);
        assert_eq!(tracked, EVENT_COUNT);
        let loaded = guard
            .storage
            .load_live_captures()
            .expect("load_live_captures");
        loaded
            .records
            .iter()
            .find(|r| r.id == record_id)
            .map(|r| r.events.len())
            .unwrap_or(0)
    };
    assert_eq!(db_event_rows, EVENT_COUNT);

    // Measure incremental `compact=1&afterEvent=N` HTTP API reads across slices.
    let auth = format!("Bearer {api_token}");
    let headers = [("Authorization", auth.as_str())];
    let offsets = [0usize, 300, 600, 1000, 1490];
    let mut compact_read_ms = Vec::new();
    for after in offsets {
        let path = format!("/api/records/{record_id}?compact=1&afterEvent={after}");
        let (st, raw, elapsed_ms) = runtime.block_on(async {
            let t0 = Instant::now();
            let (st, raw) = http_call(api_addr, Method::GET, &path, &headers, None).await;
            (st, raw, t0.elapsed().as_secs_f64() * 1000.0)
        });
        assert_eq!(st, StatusCode::OK);
        let parsed: Value = serde_json::from_slice(&raw).expect("parse compact detail");
        assert_eq!(parsed["eventsFrom"].as_u64(), Some(after as u64));
        let evs = parsed["events"].as_array().expect("events array");
        assert_eq!(evs.len(), EVENT_COUNT - after);
        if let Some(first) = evs.first() {
            assert!(first.get("raw").is_none(), "compact=1 omits raw");
            assert!(
                first.get("rawBase64").is_none(),
                "compact=1 omits rawBase64"
            );
        }
        compact_read_ms.push(elapsed_ms);
    }
    let compact_stats = summarize_ms(&compact_read_ms);

    // Isolated RecordWriteQueue async write-behind SQLite commit benchmark (1,500 events).
    let wq_dir = TempDir::new("w2-write-queue");
    let (wq_total_ms, wq_per_event_ms) = runtime.block_on(async {
        let engine = streamglass_core::EngineState::open(&wq_dir.path, 47821, None)
            .expect("open isolated EngineState");
        let shared: SharedProxyState = Arc::new(Mutex::new(engine));
        let (ev_tx, _ev_rx) = broadcast::channel::<ProxyEvent>(512);
        let wq = RecordWriteQueue::spawn(Arc::clone(&shared), ev_tx);

        let rec = CaptureRecord {
            id: "wq-sse-1500".to_string(),
            kind: "request".to_string(),
            url: "https://sse-bench.example.test/stream".to_string(),
            method: "GET".to_string(),
            started_at: 1_792_123_500.0,
            state: "streaming".to_string(),
            is_sse: Some(true),
            response: Some(HttpMessage {
                status_code: Some(200),
                headers: vec![("content-type".to_string(), "text/event-stream".to_string())],
                ..Default::default()
            }),
            ..Default::default()
        };

        let t0 = Instant::now();
        wq.save_record(rec);
        for seq in 1..=EVENT_COUNT as u64 {
            let data = format!(r#"{{"n":{seq},"pad":"{pad}"}}"#);
            let ev = SseEvent {
                event: Some("message".to_string()),
                data: Some(data.clone()),
                id: None,
                retry: None,
                raw: Some(format!("data: {data}\n\n")),
                raw_base64: None,
                dispatch: Some(true),
                sequence: seq,
                received_at: Some(1_792_123_500.0 + seq as f64 * 0.001),
                gap_ms: Some(1.0),
                forwarded: Some(true),
                forwarded_at: None,
                processed_at: None,
                timing_deferred: None,
                extra: Default::default(),
            };
            wq.append_sse_event(
                "wq-sse-1500".to_string(),
                Some(ev),
                seq,
                SseDiagnostics {
                    event_count: seq,
                    ..Default::default()
                },
                None,
            );
        }
        wq.finalize_sse(
            "wq-sse-1500".to_string(),
            "complete".to_string(),
            Some(200),
            None,
            None,
            None,
            None,
            Some(SseDiagnostics {
                event_count: EVENT_COUNT as u64,
                ..Default::default()
            }),
            1_792_123_502.0,
        );
        wq.flush().await;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let persisted = shared
            .lock()
            .records
            .get("wq-sse-1500")
            .map(|r| r.events.len());
        assert_eq!(persisted, Some(EVENT_COUNT));
        (elapsed_ms, elapsed_ms / EVENT_COUNT as f64)
    });

    println!("\n[PERF WORKLOAD 2] 1,500-event live SSE burst (ProxyRuntime + RecordWriteQueue)");
    println!(
        "  Proxy SSE burst: stream={:.2} ms ({throughput_eps:.0} events/s), post-EOF recovery={recovery_ms:.2} ms, e2e={total_e2e_ms:.2} ms, sqlite_events={db_event_rows}",
        stream_elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "  RecordWriteQueue batch SQLite commit (1,500 events): total={wq_total_ms:.2} ms, per_event={wq_per_event_ms:.4} ms/event"
    );
    println!(
        "  Incremental compact=1&afterEvent=N reads (n={}): p50={:.2} ms, p95={:.2} ms, max={:.2} ms",
        compact_stats.count, compact_stats.p50_ms, compact_stats.p95_ms, compact_stats.max_ms
    );

    assert!(
        stream_elapsed < Duration::from_secs(15),
        "1,500-event SSE burst forwarding took too long: {stream_elapsed:?}"
    );
    assert!(
        recovery_ms < 5_000.0,
        "post-EOF recovery latency too high: {recovery_ms:.2} ms"
    );
    assert!(
        compact_stats.p95_ms < 500.0,
        "compact=1&afterEvent=N read p95 too slow: {:.2} ms",
        compact_stats.p95_ms
    );

    runtime.shutdown();
}

// ============================================================================
// Workload 3: 8 MiB JSON body capture + get_record_detail + preview bounding
// ============================================================================

#[test]
fn perf_workload_3_large_json_body_and_preview_bounding() {
    let dir = TempDir::new("w3-large-json");
    let runtime = start_test_runtime(dir.path.clone());
    let bridge = RealEngineBridge::new(runtime.clone());
    let proxy_addr = runtime.proxy_addr().expect("proxy bound");

    // 1) Retained ~8 MiB JSON body (just under MAX_BODY = 8 MiB so full body is retained).
    // 2) >8 MiB JSON body (9 MiB) so streaming preview bounding kicks in (64 KiB preview, zero forwarding truncation).
    let retained_bytes = Arc::new(build_synthetic_json_body(MAX_BODY - 1024));
    let streamed_bytes = Arc::new(build_synthetic_json_body(9 * 1024 * 1024));
    assert!(retained_bytes.len() <= MAX_BODY);
    assert!(streamed_bytes.len() > MAX_BODY);

    let upstream_addr = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind large-body upstream");
        let addr = listener.local_addr().expect("upstream local_addr");
        let ret_arc = Arc::clone(&retained_bytes);
        let str_arc = Arc::clone(&streamed_bytes);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ret = Arc::clone(&ret_arc);
                let str_b = Arc::clone(&str_arc);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let ret = Arc::clone(&ret);
                        let str_b = Arc::clone(&str_b);
                        async move {
                            match req.uri().path() {
                                "/large-8mib" => Ok::<_, std::io::Error>(
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("Content-Type", "application/json")
                                        .header("Content-Length", ret.len().to_string())
                                        .body(full_body(Bytes::from(ret.as_ref().clone())))
                                        .unwrap(),
                                ),
                                "/large-9mib-streamed" => {
                                    let len = str_b.len();
                                    let (tx, rx) =
                                        mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(16);
                                    tokio::spawn(async move {
                                        for chunk in str_b.chunks(64 * 1024) {
                                            if tx
                                                .send(Ok(Frame::data(Bytes::copy_from_slice(
                                                    chunk,
                                                ))))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    });
                                    let body = ReceiverFrameStream { rx }.boxed();
                                    Ok(Response::builder()
                                        .status(StatusCode::OK)
                                        .header("Content-Type", "application/json")
                                        .header("Content-Length", len.to_string())
                                        .body(body)
                                        .unwrap())
                                }
                                _ => Ok(Response::builder()
                                    .status(StatusCode::NOT_FOUND)
                                    .body(full_body("not found"))
                                    .unwrap()),
                            }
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

    // Part A: ~8 MiB retained JSON body
    let url_8m = format!("http://{upstream_addr}/large-8mib");
    let (st_8m, recv_8m, _, fwd_8m_elapsed) =
        runtime.block_on(send_via_proxy_streaming(proxy_addr, &url_8m));
    assert_eq!(st_8m, StatusCode::OK);
    assert_eq!(
        recv_8m.len(),
        retained_bytes.len(),
        "8 MiB forwarded bytes must not be truncated"
    );
    assert_eq!(recv_8m.as_slice(), retained_bytes.as_slice());

    let id_8m = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snap = bridge.snapshot().expect("snapshot");
            if let Some(row) = snap
                .records
                .iter()
                .find(|r| r.url == url_8m && r.state == "complete")
            {
                break row.id.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for 8 MiB capture"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    let mut detail_8m_samples = Vec::with_capacity(10);
    let mut rec_8m_opt = None;
    for _ in 0..10 {
        let t0 = Instant::now();
        let rec = bridge
            .get_record_detail(id_8m.clone())
            .expect("get_record_detail 8 MiB");
        detail_8m_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        rec_8m_opt = rec;
    }
    let rec_8m = rec_8m_opt.expect("8 MiB record exists");
    let resp_8m = rec_8m.response.as_ref().expect("8 MiB response exists");
    assert_eq!(resp_8m.body.len(), retained_bytes.len());
    assert_eq!(resp_8m.body_unavailable, None);
    let detail_8m_stats = summarize_ms(&detail_8m_samples);

    // Part B: 9 MiB (> MAX_BODY) streamed JSON body -> 64 KiB preview bounding + zero forwarding truncation
    let url_9m = format!("http://{upstream_addr}/large-9mib-streamed");
    let (st_9m, recv_9m, _, fwd_9m_elapsed) =
        runtime.block_on(send_via_proxy_streaming(proxy_addr, &url_9m));
    assert_eq!(st_9m, StatusCode::OK);
    assert_eq!(
        recv_9m.len(),
        streamed_bytes.len(),
        "streamed >8 MiB response MUST forward 100% of bytes with zero truncation"
    );
    assert_eq!(recv_9m.as_slice(), streamed_bytes.as_slice());

    let id_9m = {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snap = bridge.snapshot().expect("snapshot");
            if let Some(row) = snap
                .records
                .iter()
                .find(|r| r.url == url_9m && r.state == "complete")
            {
                break row.id.clone();
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for 9 MiB streamed capture"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    let mut detail_9m_samples = Vec::with_capacity(10);
    let mut rec_9m_opt = None;
    for _ in 0..10 {
        let t0 = Instant::now();
        let rec = bridge
            .get_record_detail(id_9m.clone())
            .expect("get_record_detail streamed >8 MiB");
        detail_9m_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        rec_9m_opt = rec;
    }
    let rec_9m = rec_9m_opt.expect("9 MiB streamed record exists");
    let resp_9m = rec_9m.response.as_ref().expect("9 MiB response exists");
    assert_eq!(resp_9m.body_unavailable, None);
    assert_eq!(resp_9m.body_stored, Some(true));
    assert!(resp_9m.body_file.is_some());
    assert!(
        resp_9m.body.is_empty(),
        "streamed body should stay lazy-loaded on disk, not inline in SQLite"
    );
    assert_eq!(resp_9m.body_bytes, Some(streamed_bytes.len() as u64));
    assert_eq!(
        resp_9m.body_preview_bytes,
        Some(LARGE_BODY_PREVIEW_LIMIT as u64)
    );
    assert_eq!(
        resp_9m.body_preview.as_deref().map(str::len),
        Some(LARGE_BODY_PREVIEW_LIMIT)
    );
    assert_eq!(rec_9m.capture_warning, None);
    let detail_9m_stats = summarize_ms(&detail_9m_samples);

    println!("\n[PERF WORKLOAD 3] 8 MiB JSON body & streaming preview bounding");
    println!(
        "  Retained ~8 MiB ({} B): proxy_fwd={:.2} ms | get_record_detail (n={}): p50={:.3} ms, p95={:.3} ms, max={:.3} ms",
        retained_bytes.len(),
        fwd_8m_elapsed.as_secs_f64() * 1000.0,
        detail_8m_stats.count,
        detail_8m_stats.p50_ms,
        detail_8m_stats.p95_ms,
        detail_8m_stats.max_ms
    );
    println!(
        "  Streamed >8 MiB ({} B -> 64 KiB preview, 0 truncated forwarded bytes): proxy_fwd={:.2} ms | get_record_detail (n={}): p50={:.3} ms, p95={:.3} ms, max={:.3} ms",
        streamed_bytes.len(),
        fwd_9m_elapsed.as_secs_f64() * 1000.0,
        detail_9m_stats.count,
        detail_9m_stats.p50_ms,
        detail_9m_stats.p95_ms,
        detail_9m_stats.max_ms
    );

    assert!(
        detail_8m_stats.p95_ms < 500.0,
        "8 MiB get_record_detail p95 too slow: {:.3} ms",
        detail_8m_stats.p95_ms
    );
    assert!(
        detail_9m_stats.p95_ms < 50.0,
        "preview-bounded get_record_detail p95 too slow: {:.3} ms",
        detail_9m_stats.p95_ms
    );

    runtime.shutdown();
}

// ============================================================================
// Workload 4: Cold headless startup + ready latency & RSS memory
// ============================================================================

#[test]
fn perf_workload_4_cold_headless_startup_and_rss() {
    let bin_path = env!("CARGO_BIN_EXE_streamglass");
    const RUNS: usize = 3;
    let mut ready_samples_ms = Vec::with_capacity(RUNS);
    let mut rss_samples_mib = Vec::with_capacity(RUNS);
    let mut shutdown_samples_ms = Vec::with_capacity(RUNS);

    for run_idx in 0..RUNS {
        let dir = TempDir::new(&format!("w4-cold-{run_idx}"));
        let launch_start = Instant::now();
        let mut child = ChildGuard::new(
            Command::new(bin_path)
                .args([
                    "--headless",
                    "--proxy-port",
                    "0",
                    "--api-port",
                    "0",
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
            std::thread::sleep(Duration::from_millis(5));
        }
        let ready_ms = launch_start.elapsed().as_secs_f64() * 1000.0;

        let ready: Value = serde_json::from_str(ready_line.trim()).expect("valid ready JSON");
        assert_eq!(ready.get("status").and_then(Value::as_str), Some("ready"));
        assert!(ready.get("proxyAddr").and_then(Value::as_str).is_some());
        assert!(ready.get("apiAddr").and_then(Value::as_str).is_some());

        let pid = child.pid().expect("child pid");
        let ps_out = Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .expect("run ps -o rss=");
        assert!(ps_out.status.success(), "ps failed");
        let rss_kib: u64 = String::from_utf8_lossy(&ps_out.stdout)
            .trim()
            .parse()
            .expect("parse ps rss KiB");
        let rss_mib = rss_kib as f64 / 1024.0;

        let term_start = Instant::now();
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
        let shutdown_ms = term_start.elapsed().as_secs_f64() * 1000.0;

        ready_samples_ms.push(ready_ms);
        rss_samples_mib.push(rss_mib);
        shutdown_samples_ms.push(shutdown_ms);
    }

    let ready_stats = summarize_ms(&ready_samples_ms);
    let rss_stats = summarize_ms(&rss_samples_mib);
    let shutdown_stats = summarize_ms(&shutdown_samples_ms);

    println!("\n[PERF WORKLOAD 4] Cold `streamglass --headless` startup & RSS (n={RUNS})");
    println!(
        "  Cold ready latency: p50={:.2} ms, p95={:.2} ms, max={:.2} ms",
        ready_stats.p50_ms, ready_stats.p95_ms, ready_stats.max_ms
    );
    println!(
        "  Process RSS (`ps -o rss=`): p50={:.2} MiB, p95={:.2} MiB, max={:.2} MiB",
        rss_stats.p50_ms, rss_stats.p95_ms, rss_stats.max_ms
    );
    println!(
        "  Clean SIGTERM shutdown: p50={:.2} ms, p95={:.2} ms, max={:.2} ms",
        shutdown_stats.p50_ms, shutdown_stats.p95_ms, shutdown_stats.max_ms
    );

    assert!(
        ready_stats.max_ms < 5_000.0,
        "cold headless startup took too long: {:.2} ms",
        ready_stats.max_ms
    );
    assert!(
        rss_stats.max_ms < 256.0,
        "cold headless RSS exceeded 256 MiB ceiling: {:.2} MiB",
        rss_stats.max_ms
    );
    assert!(
        shutdown_stats.max_ms < 5_000.0,
        "headless shutdown took too long: {:.2} ms",
        shutdown_stats.max_ms
    );
}
