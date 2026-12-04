//! Exhaustive 1-to-1 route parity & error contract test suite covering every HTTP/WebSocket
//! handler and route in `streamglass-api` against `backend/api.py`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt, stream};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::Request;
use hyper::body::Frame;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde_json::{Value, json};
use streamglass_api::{ApiConfig, ApiState, build_router};
use streamglass_core::{
    ApplicationInfo, CaptureRecord, CodecProfile, EngineState, HttpMessage, MapLocalRule,
    NetworkConditioner, SseDiagnostics, SseEvent,
};
use streamglass_proxy::{ProxyConfig, ProxyRuntime};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("streamglass-api-exh-{label}-{}", Uuid::new_v4()));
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
    state: ApiState,
    client: Client<hyper_util::client::legacy::connect::HttpConnector, Full<bytes::Bytes>>,
}

impl TestServer {
    async fn start() -> Self {
        let dir = TempDir::new("srv");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();

        let engine_proxy = Arc::new(parking_lot::Mutex::new(
            EngineState::open(&dir.path, port, None).unwrap(),
        ));

        let mut pcfg = ProxyConfig::new(&dir.path);
        pcfg.mcp_approval_key = Some(b"synthetic-approval-key-0123456789".to_vec());
        let proxy = ProxyRuntime::with_config(engine_proxy, pcfg).unwrap();

        let token = "synthetic-management-token-24chars".to_string();
        let mut cfg = ApiConfig::new(port, token.clone());
        cfg.mcp_approval_key = Some(b"synthetic-approval-key-0123456789".to_vec());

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
        if !extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("host"))
        {
            builder = builder.header("Host", &self.host);
        }
        if !extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        {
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
}

fn make_record(id: &str, url: &str, started_at: f64, events: usize) -> CaptureRecord {
    let sse_events: Vec<SseEvent> = (0..events)
        .map(|n| SseEvent {
            event: Some("message".to_string()),
            data: Some(format!(r#"{{"n":{n}}}"#)),
            id: Some(format!("ev-{n}")),
            retry: None,
            raw: Some(format!("id: ev-{n}\ndata: {{\"n\":{n}}}\n\n")),
            raw_base64: None,
            dispatch: Some(true),
            sequence: (n + 1) as u64,
            received_at: Some(started_at + n as f64 * 0.05),
            gap_ms: None,
            forwarded: Some(true),
            forwarded_at: None,
            processed_at: Some(started_at + n as f64 * 0.05),
            timing_deferred: None,
            extra: Default::default(),
        })
        .collect();

    CaptureRecord {
        id: id.to_string(),
        kind: "request".to_string(),
        url: url.to_string(),
        method: "POST".to_string(),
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
            method: Some("POST".to_string()),
            headers: vec![
                ("Host".to_string(), "api.example.test".to_string()),
                ("Content-Length".to_string(), "24".to_string()),
                ("Transfer-Encoding".to_string(), "chunked".to_string()),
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
        sse_diagnostics: if events > 0 {
            Some(SseDiagnostics {
                headers_at: Some(started_at),
                first_event_at: Some(started_at),
                last_event_at: Some(started_at + (events.saturating_sub(1)) as f64 * 0.05),
                event_count: events as u64,
                ..Default::default()
            })
        } else {
            None
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn state_etag_if_none_match_and_router_fallbacks() {
    let srv = TestServer::start().await;

    // Health route
    let (status, hdrs, health) = srv.json_req(Method::GET, "/api/health", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(health["status"], "ok");
    assert_eq!(hdrs.get("cache-control").unwrap(), "no-store");

    // Router 404 & 405 JSON envelopes matching backend/api.py:47-48
    let (status, _, not_found) = srv
        .json_req(Method::GET, "/api/does-not-exist", &[], None)
        .await;
    assert_eq!(status, 404);
    assert_eq!(not_found["error"]["code"], "http_error");
    assert_eq!(not_found["error"]["message"], "Not Found");

    let (status, _, method_not_allowed) = srv.json_req(Method::POST, "/api/state", &[], None).await;
    assert_eq!(status, 405);
    assert_eq!(method_not_allowed["error"]["code"], "http_error");
    assert_eq!(method_not_allowed["error"]["message"], "Method Not Allowed");

    // ETag quoting & If-None-Match variants
    let (status, hdrs, state_body) = srv.json_req(Method::GET, "/api/state", &[], None).await;
    assert_eq!(status, 200);
    let etag = state_body["etag"].as_str().unwrap();
    let quoted_etag = format!("\"{etag}\"");
    assert_eq!(hdrs.get("etag").unwrap().to_str().unwrap(), quoted_etag);

    for inm in [
        quoted_etag.as_str(),
        &format!("W/{quoted_etag}"),
        "*",
        &format!("\"other\", {quoted_etag}"),
    ] {
        let (st, resp_hdrs, raw) = srv
            .req(Method::GET, "/api/state", &[("If-None-Match", inm)], None)
            .await;
        assert_eq!(st, 304, "If-None-Match={inm} should return 304");
        assert!(raw.is_empty());
        assert_eq!(
            resp_hdrs.get("etag").unwrap().to_str().unwrap(),
            quoted_etag
        );
        assert_eq!(resp_hdrs.get("cache-control").unwrap(), "no-store");
    }

    // Mismatched If-None-Match returns 200
    let (status, _, _) = srv
        .json_req(
            Method::GET,
            "/api/state",
            &[("If-None-Match", "\"stale-etag\"")],
            None,
        )
        .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn export_record_all_formats_export_all_and_record_subroutes() {
    let srv = TestServer::start().await;

    let mut rec_sse = make_record("rec-sse", "https://api.example.test/stream", 10.0, 2);
    rec_sse.application = Some(ApplicationInfo {
        id: Some("app-1".to_string()),
        name: Some("AppOne".to_string()),
        icon: Some("data:image/png;base64,AAAA".to_string()),
        ..Default::default()
    });
    let mut rec_bin = make_record("rec-bin", "https://api.example.test/bin", 5.0, 0);
    rec_bin.request.as_mut().unwrap().body_base64 =
        base64::engine::general_purpose::STANDARD.encode(b"\x00\xffbin");

    let mut rec_tunnel = CaptureRecord {
        id: "rec-tun".to_string(),
        kind: "tunnel".to_string(),
        url: "https://tunnel.example.test:443".to_string(),
        method: "CONNECT".to_string(),
        device: "127.0.0.1".to_string(),
        started_at: 15.0,
        state: "connected".to_string(),
        ..Default::default()
    };
    rec_tunnel.is_encrypted = Some(true);

    let mut rec_unavail = make_record("rec-unavail", "https://api.example.test/streamed", 20.0, 0);
    rec_unavail.response.as_mut().unwrap().body_unavailable = Some(true);

    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(rec_sse).unwrap();
        guard.save_record(rec_bin).unwrap();
        guard.save_record(rec_tunnel).unwrap();
        guard.save_record(rec_unavail).unwrap();
    }

    // GET /api/export/{id} defaults to body-only JSON/plain-text and respects exportIncludeMetadata
    let (status, hdrs, req_bytes) = srv
        .req(Method::GET, "/api/export/rec-sse?format=request", &[], None)
        .await;
    assert_eq!(status, 200);
    let disposition = hdrs.get("content-disposition").unwrap().to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"1_"),
        "{disposition}"
    );
    assert!(
        disposition.ends_with("_stream_request.json\""),
        "{disposition}"
    );
    let req_json: Value = serde_json::from_slice(&req_bytes).unwrap();
    assert_eq!(req_json, json!({ "searchId": "search-99" }));

    let (status, hdrs, resp_bytes) = srv
        .req(
            Method::GET,
            "/api/export/rec-bin?format=response",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    let disposition = hdrs.get("content-disposition").unwrap().to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"2_"),
        "{disposition}"
    );
    assert!(
        disposition.ends_with("_bin_response.json\""),
        "{disposition}"
    );
    let resp_json: Value = serde_json::from_slice(&resp_bytes).unwrap();
    assert_eq!(resp_json, json!({ "ok": true }));

    let (status, hdrs, ev_bytes) = srv
        .req(Method::GET, "/api/export/rec-sse?format=events", &[], None)
        .await;
    assert_eq!(status, 200);
    let disposition = hdrs.get("content-disposition").unwrap().to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"1_"),
        "{disposition}"
    );
    assert!(
        disposition.ends_with("_stream_event.json\""),
        "{disposition}"
    );
    let ev_json: Value = serde_json::from_slice(&ev_bytes).unwrap();
    assert_eq!(ev_json, json!([{ "n": 0 }, { "n": 1 }]));

    // Text curl export strips Host/Content-Length/Transfer-Encoding
    let (status, hdrs, curl_txt) = srv
        .req(Method::GET, "/api/export/rec-sse?format=curl", &[], None)
        .await;
    assert_eq!(status, 200);
    let disposition = hdrs.get("content-disposition").unwrap().to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"1_"),
        "{disposition}"
    );
    assert!(disposition.ends_with("_stream_curl.sh\""), "{disposition}");
    let curl_str = String::from_utf8(curl_txt.to_vec()).unwrap();
    assert!(curl_str.contains("curl -X POST https://api.example.test/stream"));
    assert!(curl_str.contains("-H 'X-Request-Id: req-rec-sse'"));
    assert!(!curl_str.contains("Content-Length"));
    assert!(!curl_str.contains("Transfer-Encoding"));
    assert!(!curl_str.contains("Host:"));
    assert!(curl_str.contains("--data-binary"));

    // Binary curl export uses printf | base64 --decode | curl ... --data-binary @-
    let (status, _, curl_bin) = srv
        .req(Method::GET, "/api/export/rec-bin?format=curl", &[], None)
        .await;
    assert_eq!(status, 200);
    let curl_bin_str = String::from_utf8(curl_bin.to_vec()).unwrap();
    assert!(curl_bin_str.starts_with("printf %s "));
    assert!(curl_bin_str.contains("| base64 --decode | curl -X POST"));
    assert!(curl_bin_str.contains("--data-binary @-"));

    // Export error contracts
    let (status, _, err_nf) = srv
        .json_req(Method::GET, "/api/export/missing", &[], None)
        .await;
    assert_eq!(status, 404);
    assert_eq!(err_nf["error"]["code"], "http_error");

    let (status, _, err_tun) = srv
        .json_req(Method::GET, "/api/export/rec-tun", &[], None)
        .await;
    assert_eq!(status, 400);
    assert_eq!(err_tun["error"]["code"], "invalid_request");

    let (status, _, err_unavail) = srv
        .json_req(
            Method::GET,
            "/api/export/rec-unavail?format=response",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(err_unavail["error"]["code"], "invalid_request");

    let (status, _, err_fmt) = srv
        .json_req(Method::GET, "/api/export/rec-sse?format=xml", &[], None)
        .await;
    assert_eq!(status, 400);
    assert_eq!(err_fmt["error"]["code"], "invalid_request");

    // GET /api/export-all streams v1 JSON ordered by startedAt ascending
    let (status, hdrs, all_bytes) = srv.req(Method::GET, "/api/export-all", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(
        hdrs.get("content-disposition").unwrap(),
        "attachment; filename=\"streamglass-session.json\""
    );
    assert_eq!(hdrs.get("cache-control").unwrap(), "no-store");
    let all_json: Value = serde_json::from_slice(&all_bytes).unwrap();
    assert_eq!(all_json["format"], "streamglass-session");
    assert_eq!(all_json["version"], 1);
    assert!(all_json["exportedAt"].is_string());
    assert_eq!(all_json["recordCount"], 4);
    let recs = all_json["records"].as_array().unwrap();
    assert_eq!(recs[0]["id"], "rec-bin"); // startedAt 5.0
    assert_eq!(recs[1]["id"], "rec-sse"); // startedAt 10.0
    assert_eq!(recs[2]["id"], "rec-tun"); // startedAt 15.0
    assert_eq!(recs[3]["id"], "rec-unavail"); // startedAt 20.0
    assert!(recs[1]["events"][0]["rawBase64"].is_string());

    // GET /api/records/{id}/body error contracts & request stage
    let (status, _, req_body) = srv
        .req(
            Method::GET,
            "/api/records/rec-sse/body?stage=request",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(req_body.as_ref(), br#"{"searchId":"search-99"}"#);

    let (status, _, bad_stage) = srv
        .json_req(
            Method::GET,
            "/api/records/rec-sse/body?stage=event",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad_stage["error"]["code"], "invalid_request");

    let (status, _, tun_body) = srv
        .json_req(Method::GET, "/api/records/rec-tun/body", &[], None)
        .await;
    assert_eq!(status, 400);
    assert_eq!(tun_body["error"]["code"], "invalid_request");

    let (status, _, unavail_body) = srv
        .json_req(Method::GET, "/api/records/rec-unavail/body", &[], None)
        .await;
    assert_eq!(status, 400);
    assert_eq!(unavail_body["error"]["code"], "invalid_request");

    // GET /api/records/{id}, /events (200), /analysis (200), /pin (200)
    let (status, _, rec_detail) = srv
        .json_req(
            Method::GET,
            "/api/records/rec-sse?compact=1&afterEvent=1",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(rec_detail["eventsFrom"], 1);
    assert_eq!(rec_detail["isSSE"], true);

    let (status, _, ev_200) = srv
        .json_req(
            Method::GET,
            "/api/records/rec-sse/events?compact=1",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(ev_200["events"].as_array().unwrap().len(), 2);

    let (status, _, an_200) = srv
        .json_req(Method::GET, "/api/records/rec-sse/analysis", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(an_200["id"], "rec-sse");

    let (status, _, pin_200) = srv
        .json_req(
            Method::POST,
            "/api/records/rec-sse/pin",
            &[],
            Some(json!({ "pinned": true })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(pin_200, json!({ "id": "rec-sse", "pinned": true }));

    // GET /api/search & POST /api/search
    let (status, _, gs) = srv
        .json_req(
            Method::GET,
            "/api/search?scope=url&q=stream&mode=ends_with",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(gs["ids"], json!(["rec-sse"]));

    let (status, _, ps) = srv
        .json_req(
            Method::POST,
            "/api/search",
            &[],
            Some(json!({ "scope": "url", "q": "bin", "mode": "contains" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(ps["ids"], json!(["rec-bin"]));

    // POST /api/records/{id}/pin checks 404 before body validation
    let (status, _, pin_nf) = srv
        .json_req(
            Method::POST,
            "/api/records/missing/pin",
            &[],
            Some(json!({ "wrong": 1 })),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(pin_nf["error"]["code"], "http_error");

    // PATCH /api/records/{id}/annotation validation & 404
    let (status, _, ann_ok) = srv
        .json_req(
            Method::PATCH,
            "/api/records/rec-sse/annotation",
            &[],
            Some(json!({ "note": "important", "color": "green" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(ann_ok, json!({ "note": "important", "color": "green" }));

    let (status, _, ann_bad) = srv
        .json_req(
            Method::PATCH,
            "/api/records/rec-sse/annotation",
            &[],
            Some(json!({ "note": "x", "color": "orange" })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(ann_bad["error"]["code"], "invalid_request");

    let (status, _, ann_nf) = srv
        .json_req(
            Method::PATCH,
            "/api/records/missing/annotation",
            &[],
            Some(json!({ "note": "x", "color": "blue" })),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(ann_nf["error"]["code"], "http_error");

    // PUT /api/records/{id}/note preserves existing color when omitted
    let (status, _, note_keep) = srv
        .json_req(
            Method::PUT,
            "/api/records/rec-sse/note",
            &[],
            Some(json!({ "note": "updated note" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        note_keep,
        json!({ "note": "updated note", "color": "green" })
    );

    // DELETE /api/records/{id} and DELETE /api/records?device= (empty device deletes all)
    let (status, _, del_one) = srv
        .json_req(Method::DELETE, "/api/records/rec-unavail", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(del_one["deleted"], 1);

    let (status, _, del_empty_dev) = srv
        .json_req(Method::DELETE, "/api/records?device=", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(del_empty_dev["deleted"], 3);
}

#[tokio::test]
async fn scripted_custom_fields_endpoint_and_errors() {
    let srv = TestServer::start().await;

    let mut rec = make_record("rec-f", "https://api.example.test/items", 10.0, 0);
    rec.response.as_mut().unwrap().body = r#"{"items":["alpha","beta"]}"#.to_string();
    let rec_tun = CaptureRecord {
        id: "rec-t".to_string(),
        kind: "tunnel".to_string(),
        url: "https://tun.example.test:443".to_string(),
        method: "CONNECT".to_string(),
        device: "127.0.0.1".to_string(),
        started_at: 11.0,
        state: "connected".to_string(),
        ..Default::default()
    };
    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(rec).unwrap();
        guard.save_record(rec_tun).unwrap();
    }

    let (status, _, _) = srv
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
                    "fields": [
                        {
                            "id": "f-plain",
                            "name": "Plain",
                            "locations": [{
                                "pattern": "*",
                                "method": "*",
                                "source": "request",
                                "path": "$.searchId"
                            }]
                        },
                        {
                            "id": "f-script",
                            "name": "UpperItems",
                            "locations": [{
                                "pattern": "*",
                                "method": "*",
                                "source": "response",
                                "path": "$.items[*]"
                            }],
                            "script": "const onCustomField = (values, ctx) => values.map(v => ctx.method + ':' + v.toUpperCase());"
                        }
                    ],
                    "assertions": [],
                    "views": []
                }
            })),
        )
        .await;
    assert_eq!(status, 200);

    let (status, _, fields) = srv
        .json_req(Method::GET, "/api/records/rec-f/fields", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(fields["id"], "rec-f");
    assert!(fields["rev"].is_number());
    assert_eq!(fields["fields"][0]["values"], json!(["search-99"]));
    assert_eq!(
        fields["fields"][1]["values"],
        json!(["POST:ALPHA", "POST:BETA"])
    );
    assert_eq!(fields["fields"][1]["state"], "found");

    // Tunnel returns empty fields
    let (status, _, tun_fields) = srv
        .json_req(Method::GET, "/api/records/rec-t/fields", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(tun_fields["fields"], json!([]));

    // Missing record returns 404
    let (status, _, nf) = srv
        .json_req(Method::GET, "/api/records/missing/fields", &[], None)
        .await;
    assert_eq!(status, 404);
    assert_eq!(nf["error"]["code"], "http_error");
}

#[tokio::test]
async fn pending_decode_approval_and_resolve_parity() {
    let srv = TestServer::start().await;

    // Configure base64 codec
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

    // Start local origin returning base64-encoded body
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let encoded_payload = base64::engine::general_purpose::STANDARD.encode(b"decoded-secret-text");
    let encoded_for_route = encoded_payload.clone();
    let origin_router = axum::Router::new().route(
        "/secret",
        axum::routing::get(move || {
            let body = encoded_for_route.clone();
            async move { body }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(origin_listener, origin_router).await;
    });

    // Pick proxy port & start proxy
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = probe.local_addr().unwrap().port();
    drop(probe);

    let (status, _, _) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "proxyPort": proxy_port, "proxyEnabled": true })),
        )
        .await;
    assert_eq!(status, 200);

    // Install response breakpoint rule
    let rules_rev = srv.json_req(Method::GET, "/api/rules", &[], None).await.2["revision"]
        .as_u64()
        .unwrap();
    let (status, _, _) = srv
        .json_req(
            Method::PUT,
            "/api/rules",
            &[],
            Some(json!({
                "revision": rules_rev,
                "rules": [{
                    "id": "bp-resp",
                    "name": "Break response",
                    "pattern": "*127.0.0.1*/secret*",
                    "method": "GET",
                    "stages": ["response"],
                    "breakpoint": true,
                    "enabled": true
                }]
            })),
        )
        .await;
    assert_eq!(status, 200);

    // Send HTTP request through proxy
    let proxy_addr: SocketAddr = format!("127.0.0.1:{proxy_port}").parse().unwrap();
    let target_url = format!("http://{}/secret", origin_addr);
    let (resp_tx, resp_rx) = oneshot::channel::<String>();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let req_raw = format!(
            "GET {target_url} HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req_raw.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let _ = resp_tx.send(String::from_utf8_lossy(&buf).to_string());
    });

    // Wait for response breakpoint gate
    let mut gate_token = None;
    let mut gate_val = Value::Null;
    for _ in 0..40 {
        let (_, _, pending) = srv.json_req(Method::GET, "/api/pending", &[], None).await;
        if let Some(first) = pending["pending"].as_array().and_then(|a| a.first()) {
            gate_token = first["token"].as_str().map(str::to_string);
            gate_val = first["value"].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let token = gate_token.expect("response breakpoint gate opened");

    // POST /api/pending/{token}/decode
    let (status, _, decoded) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/decode"),
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(decoded["codecId"], "b64");
    assert_eq!(decoded["body"], "decoded-secret-text");
    assert_eq!(decoded["editable"], true);
    assert!(decoded["warning"].is_string());

    // Invalid option key on /decode -> 400
    let (status, _, bad_opt) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/decode"),
            &[],
            Some(json!({ "codecId": 123 })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad_opt["error"]["code"], "invalid_request");

    // POST /api/pending/{token}/approval with edited status returns response approval preview
    let mut edited_resp = gate_val.clone();
    edited_resp["statusCode"] = json!(201);
    let (status, _, resp_preview) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/approval"),
            &[],
            Some(edited_resp),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(resp_preview["approval"]["kind"], "response");
    assert_eq!(
        resp_preview["approval"]["changes"]["status"],
        json!([200, 201])
    );
    assert_eq!(
        resp_preview["approval"]["stamp"].as_str().unwrap().len(),
        64
    );

    // POST /api/pending/{token}/resolve with drop vs /api/pending/{token} with continue
    let (status, _, resolved) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/resolve"),
            &[],
            Some(json!({
                "action": "continue",
                "value": gate_val,
                "decoded": {
                    "codecId": "b64",
                    "body": "reencoded-edited-text"
                }
            })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(resolved, json!({ "ok": true }));

    let http_resp = tokio::time::timeout(Duration::from_secs(3), resp_rx)
        .await
        .unwrap()
        .unwrap();
    let expected_b64 = base64::engine::general_purpose::STANDARD.encode(b"reencoded-edited-text");
    assert!(
        http_resp.contains(&expected_b64),
        "expected re-encoded body {expected_b64}, got: {http_resp}"
    );

    // Stale token on /decode -> 409 http_error
    let (status, _, stale_dec) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/decode"),
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(stale_dec["error"]["code"], "http_error");
    assert_eq!(
        stale_dec["error"]["message"],
        "Breakpoint is no longer pending"
    );

    // Stale token on /approval and /resolve even with empty body -> 409 stale_gate
    let (status, _, stale_app) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}/approval"),
            &[],
            Some(json!([])),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(stale_app["error"]["code"], "stale_gate");

    let (status, _, stale_res) = srv
        .json_req(
            Method::POST,
            &format!("/api/pending/{token}"),
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(stale_res["error"]["code"], "stale_gate");

    srv.state.proxy.stop(Some("test complete")).await;
}

#[tokio::test]
async fn sessions_import_concurrent_lock_size_cap_and_export_delete_lock() {
    let srv = TestServer::start().await;

    let rec = make_record("rec-s1", "https://api.example.test/s1", 10.0, 0);
    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(rec).unwrap();
    }

    let (status, _, created) = srv
        .json_req(
            Method::POST,
            "/api/sessions",
            &[],
            Some(json!({ "name": "Lock Archive" })),
        )
        .await;
    assert_eq!(status, 201);
    let sid = created["id"].as_str().unwrap().to_string();

    // 1. Concurrent export / delete lock when session export is active
    srv.state.archive_readers.lock().insert(sid.clone());

    let (status, _, del_conflict) = srv
        .json_req(Method::DELETE, &format!("/api/sessions/{sid}"), &[], None)
        .await;
    assert_eq!(status, 409);
    assert_eq!(del_conflict["error"]["code"], "http_error");
    assert_eq!(
        del_conflict["error"]["message"],
        "This session is being exported. Try deleting it after export finishes."
    );

    let (status, _, exp_conflict) = srv
        .json_req(
            Method::GET,
            &format!("/api/sessions/{sid}/export"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(exp_conflict["error"]["code"], "http_error");
    assert_eq!(
        exp_conflict["error"]["message"],
        "This session is already being exported"
    );

    srv.state.archive_readers.lock().remove(&sid);

    // Export succeeds once lock released
    let (status, hdrs, ndjson) = srv
        .req(
            Method::GET,
            &format!("/api/sessions/{sid}/export"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(hdrs.get("content-type").unwrap(), "application/x-ndjson");

    // 2. Concurrent import 409 lock
    let held_import = srv.state.import_lock.lock().await;
    let (status, _, imp_conflict_bytes) = srv
        .req(
            Method::POST,
            "/api/sessions/import",
            &[("Content-Type", "application/x-ndjson")],
            Some(ndjson.clone()),
        )
        .await;
    assert_eq!(status, 409);
    let imp_conflict: Value = serde_json::from_slice(&imp_conflict_bytes).unwrap();
    assert_eq!(imp_conflict["error"]["code"], "http_error");
    assert_eq!(
        imp_conflict["error"]["message"],
        "Another session import is in progress"
    );
    drop(held_import);

    // Valid import (201), list, get, rename, session record, delete (200)
    let (status, _, imp_ok_bytes) = srv
        .req(
            Method::POST,
            "/api/sessions/import",
            &[("Content-Type", "application/x-ndjson")],
            Some(ndjson),
        )
        .await;
    assert_eq!(status, 201);
    let imp_ok: Value = serde_json::from_slice(&imp_ok_bytes).unwrap();
    let imp_sid = imp_ok["id"].as_str().unwrap().to_string();

    let (status, _, sess_list) = srv.json_req(Method::GET, "/api/sessions", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(sess_list["sessions"].as_array().unwrap().len(), 2);

    let (status, _, sess_detail) = srv
        .json_req(Method::GET, &format!("/api/sessions/{imp_sid}"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(sess_detail["readOnly"], true);

    let (status, _, sess_rec) = srv
        .json_req(
            Method::GET,
            &format!("/api/sessions/{imp_sid}/records/rec-s1"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(sess_rec["archiveSnapshot"], true);

    let (status, _, sess_renamed) = srv
        .json_req(
            Method::PATCH,
            &format!("/api/sessions/{imp_sid}"),
            &[],
            Some(json!({ "name": "Renamed Lock Archive" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(sess_renamed["name"], "Renamed Lock Archive");

    let (status, _, sess_del) = srv
        .json_req(
            Method::DELETE,
            &format!("/api/sessions/{imp_sid}"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(sess_del["deleted"], imp_sid);

    // 3. Streamed > 256 MiB + 64 KiB import size cap rejection without buffering forever
    let chunk_size = 8 * 1024 * 1024;
    let num_chunks = 33usize; // 264 MiB > MAX_ARCHIVE_WIRE_BYTES (256 MiB + 64 KiB)
    let big_chunk = bytes::Bytes::from(vec![b' '; chunk_size]);
    let body_stream = stream::iter((0..num_chunks).map(move |_| {
        Ok::<Frame<bytes::Bytes>, std::convert::Infallible>(Frame::data(big_chunk.clone()))
    }));
    let stream_client: Client<hyper_util::client::legacy::connect::HttpConnector, StreamBody<_>> =
        Client::builder(TokioExecutor::new()).build_http();
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{}/api/sessions/import", srv.addr))
        .header("Host", &srv.host)
        .header("Authorization", format!("Bearer {}", srv.token))
        .header("Content-Type", "application/x-ndjson")
        .body(StreamBody::new(body_stream))
        .unwrap();
    let resp = stream_client.request(req).await.unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let err_json: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(err_json["error"]["code"], "invalid_request");
    assert_eq!(
        err_json["error"]["message"],
        "Session import exceeds 256 MiB"
    );
}

#[tokio::test]
async fn websocket_coalescing_and_4096_byte_message_cap() {
    let srv = TestServer::start().await;

    let ws_url = format!("ws://{}/api/ws", srv.host);
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req.headers_mut().insert(
        "Authorization",
        HeaderValue::from_str(&format!("Bearer {}", srv.token)).unwrap(),
    );
    let tcp = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async(ws_req, tcp).await.unwrap();

    // Initial state frame on connect
    let init_txt = ws.next().await.unwrap().unwrap().into_text().unwrap();
    let init: Value = serde_json::from_str(&init_txt).unwrap();
    assert_eq!(init["type"], "state");
    let rev0 = init["data"]["revision"].as_u64().unwrap();

    // Client message within 4096 bytes is ignored and socket stays open
    ws.send(WsMessage::Text("ping-ignored".into()))
        .await
        .unwrap();

    // Rapid mutations within <50 ms coalesce into one 150 ms tick push
    {
        let mut guard = srv.state.engine.lock();
        guard
            .save_record(make_record("ws-1", "https://api.example.test/1", 1.0, 0))
            .unwrap();
        guard
            .save_record(make_record("ws-2", "https://api.example.test/2", 2.0, 0))
            .unwrap();
        guard
            .save_record(make_record("ws-3", "https://api.example.test/3", 3.0, 0))
            .unwrap();
    }

    let coalesced_txt = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .expect("coalesced ws update")
        .unwrap()
        .unwrap()
        .into_text()
        .unwrap();
    let coalesced: Value = serde_json::from_str(&coalesced_txt).unwrap();
    assert_eq!(coalesced["type"], "state");
    assert!(coalesced["data"]["revision"].as_u64().unwrap() >= rev0 + 3);
    assert_eq!(coalesced["data"]["records"].as_array().unwrap().len(), 3);

    // No extra redundant state push should follow immediately
    let extra = tokio::time::timeout(Duration::from_millis(250), ws.next()).await;
    assert!(
        extra.is_err(),
        "coalesced push should not emit extra frames"
    );

    // Sending > 4096-byte message causes server to drop/close the connection
    let oversize = "x".repeat(4097);
    let _ = ws.send(WsMessage::Text(oversize.into())).await;
    let closed_res = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(msg) = ws.next().await {
            match msg {
                Ok(WsMessage::Close(_)) | Err(_) => return true,
                Ok(_) => {}
            }
        }
        true
    })
    .await;
    assert!(
        closed_res.is_ok(),
        "oversize WS message (>4096B) must close socket"
    );
}

#[tokio::test]
async fn remaining_routes_lifecycle_proxy_replay_jobs_tools_and_error_contracts() {
    let srv = TestServer::start().await;

    // 1. Proxy start / stop / lan / replay / replay-jobs live lifecycle
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = probe.local_addr().unwrap().port();
    drop(probe);

    // Start origin for live replay & replay-jobs
    let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin_router = axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
    tokio::spawn(async move {
        let _ = axum::serve(origin_listener, origin_router).await;
    });

    // Stopped proxy errors on POST /api/replay and POST /api/replay-jobs
    let (status, _, rep_stopped) = srv
        .json_req(
            Method::POST,
            "/api/replay-jobs",
            &[],
            Some(json!({ "bad": true })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(
        rep_stopped["error"]["message"],
        "Start the proxy before sending repeated requests"
    );

    // Configure port, stop then start via /api/proxy/stop and /api/proxy/start
    let (status, _, _) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "proxyPort": proxy_port, "proxyEnabled": false })),
        )
        .await;
    assert_eq!(status, 200);

    let (status, _, stopped) = srv
        .json_req(Method::POST, "/api/proxy/stop", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(stopped["proxyRunning"], false);

    let (status, _, started) = srv
        .json_req(Method::POST, "/api/proxy/start", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(started["proxyRunning"], true);

    // GET /api/settings, POST /api/capture/pause, POST /api/capture/resume, POST /api/wake, GET /api/certificate
    let (status, _, get_set) = srv.json_req(Method::GET, "/api/settings", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(get_set["proxyRunning"], true);

    let (status, _, paused) = srv
        .json_req(Method::POST, "/api/capture/pause", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(paused["capturePaused"], true);

    let (status, _, resumed) = srv
        .json_req(Method::POST, "/api/capture/resume", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(resumed["capturePaused"], false);

    let (status, _, wake_res) = srv.json_req(Method::POST, "/api/wake", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(wake_res["restartedListener"], false);

    let (status, _, cert_bytes) = srv.req(Method::GET, "/api/certificate", &[], None).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&cert_bytes).contains("BEGIN CERTIFICATE"));

    // GET /api/lan, POST /api/lan-devices, DELETE /api/lan-devices/{address}
    let (status, _, lan_info) = srv.json_req(Method::GET, "/api/lan", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(lan_info["lanDeviceTtlSeconds"], 86400);
    assert!(lan_info["lanDevices"].is_array());
    assert!(lan_info["lanRequests"].is_array());

    let (status, _, lan_add) = srv
        .json_req(
            Method::POST,
            "/api/lan-devices",
            &[],
            Some(json!({ "address": "192.168.1.99", "allow": true })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(lan_add["lanDevices"], json!(["192.168.1.99"]));

    let (status, _, lan_del) = srv
        .json_req(Method::DELETE, "/api/lan-devices/192.168.1.99", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(lan_del["lanDevices"], json!([]));

    // GET /api/replay-jobs
    let (status, _, rj_list) = srv
        .json_req(Method::GET, "/api/replay-jobs", &[], None)
        .await;
    assert_eq!(status, 200);
    assert!(rj_list["jobs"].is_array());

    // POST /api/replay -> 202
    let target_url = format!("http://{}/ping", origin_addr);
    let (status, _, rep_ok) = srv
        .json_req(
            Method::POST,
            "/api/replay",
            &[],
            Some(json!({
                "url": target_url,
                "method": "GET",
                "headers": [],
                "bodyBase64": ""
            })),
        )
        .await;
    assert_eq!(status, 202);
    assert!(rep_ok["id"].is_string());

    // POST /api/replay-jobs -> 202, concurrent -> 409 http_error, GET /api/replay-jobs/{job} -> 200,
    // POST /api/replay-jobs/{job}/cancel -> 200, DELETE /api/replay-jobs/{job} -> 200
    let (status, _, job1) = srv
        .json_req(
            Method::POST,
            "/api/replay-jobs",
            &[],
            Some(json!({
                "request": {
                    "url": format!("http://{}/ping", origin_addr),
                    "method": "GET",
                    "headers": [],
                    "bodyBase64": ""
                },
                "count": 5,
                "intervalMs": 200,
                "timeoutMs": 5000,
                "stopOnError": false,
                "confirmSend": true
            })),
        )
        .await;
    assert_eq!(status, 202);
    let job_id = job1["id"].as_str().unwrap().to_string();

    let (status, _, job_conflict) = srv
        .json_req(
            Method::POST,
            "/api/replay-jobs",
            &[],
            Some(json!({
                "request": {
                    "url": format!("http://{}/ping", origin_addr),
                    "method": "GET",
                    "headers": [],
                    "bodyBase64": ""
                },
                "count": 1,
                "intervalMs": 0,
                "timeoutMs": 5000,
                "stopOnError": false,
                "confirmSend": true
            })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(job_conflict["error"]["code"], "http_error");

    let (status, _, job_get) = srv
        .json_req(
            Method::GET,
            &format!("/api/replay-jobs/{job_id}"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(job_get["id"], job_id);

    let (status, _, job_cancel) = srv
        .json_req(
            Method::POST,
            &format!("/api/replay-jobs/{job_id}/cancel"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert!(matches!(
        job_cancel["state"].as_str().unwrap(),
        "cancelled" | "complete"
    ));

    let (status, _, job_del) = srv
        .json_req(
            Method::DELETE,
            &format!("/api/replay-jobs/{job_id}"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(job_del["id"], job_id);

    let (status, _, job_nf) = srv
        .json_req(Method::GET, "/api/replay-jobs/unknown-job", &[], None)
        .await;
    assert_eq!(status, 404);
    assert_eq!(job_nf["error"]["code"], "http_error");

    // 2. PUT /api/rules conflict wins over invalid rules & rejects null folderId
    let (status, _, rules_conflict) = srv
        .json_req(
            Method::PUT,
            "/api/rules",
            &[],
            Some(json!({ "revision": 999, "rules": "not-an-array" })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(rules_conflict["error"]["code"], "revision_conflict");
    assert_eq!(rules_conflict["rulesRevision"], 0);

    let (status, _, null_fid) = srv
        .json_req(
            Method::PUT,
            "/api/rules",
            &[],
            Some(json!({
                "revision": 0,
                "rules": [{
                    "id": "r1",
                    "pattern": "*",
                    "stages": ["request"],
                    "folderId": null
                }]
            })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(null_fid["error"]["code"], "invalid_request");

    // 3. POST /api/folders, PATCH /api/folders/{id}, DELETE /api/folders/{id}
    let (status, _, folder_ok) = srv
        .json_req(
            Method::POST,
            "/api/folders",
            &[],
            Some(json!({ "name": "TempFolder", "kind": "breakpoints" })),
        )
        .await;
    assert_eq!(status, 201);
    let fid = folder_ok["id"].as_str().unwrap().to_string();

    let (status, _, folder_patched) = srv
        .json_req(
            Method::PATCH,
            &format!("/api/folders/{fid}"),
            &[],
            Some(json!({ "name": "TempFolderRenamed" })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(folder_patched["name"], "TempFolderRenamed");

    let (status, _, folder_del) = srv
        .json_req(Method::DELETE, &format!("/api/folders/{fid}"), &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(folder_del["ok"], true);

    let (status, _, folder_nf) = srv
        .json_req(
            Method::PATCH,
            "/api/folders/missing-folder",
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(folder_nf["error"]["code"], "http_error");

    // 4. GET/PUT /api/traffic-tools conflict wins over invalid config & rejects null optional fields
    let (status, _, tt_get) = srv
        .json_req(Method::GET, "/api/traffic-tools", &[], None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(tt_get["revision"], 0);

    let (status, _, tt_conflict) = srv
        .json_req(
            Method::PUT,
            "/api/traffic-tools",
            &[],
            Some(json!({ "revision": 999, "config": "bad" })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(tt_conflict["error"]["code"], "revision_conflict");
    assert_eq!(tt_conflict["trafficToolsRevision"], 0);

    let (status, _, tt_null_port) = srv
        .json_req(
            Method::PUT,
            "/api/traffic-tools",
            &[],
            Some(json!({
                "revision": 0,
                "config": {
                    "mapLocalRules": [],
                    "mapRemoteRules": [{
                        "id": "mr1",
                        "name": "MR",
                        "enabled": true,
                        "method": "*",
                        "pattern": "*",
                        "scheme": "https",
                        "host": "example.test",
                        "port": null
                    }],
                    "network": NetworkConditioner::default()
                }
            })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(tt_null_port["error"]["code"], "invalid_request");

    // 5. GET/PUT /api/workspace-config & POST /api/workspaces/apply
    let mut ws = srv
        .json_req(Method::GET, "/api/workspace-config", &[], None)
        .await
        .2;
    let (status, _, ws_applied) = srv
        .json_req(Method::POST, "/api/workspaces/apply", &[], Some(ws.clone()))
        .await;
    assert_eq!(status, 200);
    assert!(ws_applied["tlsDomains"].is_array());

    ws["folders"] = json!([{ "id": "f1", "name": "F", "kind": "breakpoints", "extra": 1 }]);
    let (status, _, ws_bad_folder) = srv
        .json_req(Method::PUT, "/api/workspace-config", &[], Some(ws))
        .await;
    assert_eq!(status, 400);
    assert_eq!(ws_bad_folder["error"]["code"], "invalid_request");

    // 5b. GET/PUT /api/scenarios
    let (status, _, sc_put) = srv
        .json_req(
            Method::PUT,
            "/api/scenarios",
            &[],
            Some(json!({ "rules": [] })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(sc_put["rules"], json!([]));

    let (status, _, sc_get) = srv.json_req(Method::GET, "/api/scenarios", &[], None).await;
    assert_eq!(status, 200);
    assert_eq!(sc_get["rules"], json!([]));

    // 6. PUT /api/productivity conflict returns 409 http_error + GET /api/analysis + GET /api/journeys
    let (status, _, prod_get) = srv
        .json_req(Method::GET, "/api/productivity", &[], None)
        .await;
    assert_eq!(status, 200);
    let prod_rev = prod_get["revision"].as_u64().unwrap();
    let (status, _, prod_conflict) = srv
        .json_req(
            Method::PUT,
            "/api/productivity",
            &[],
            Some(json!({ "revision": prod_rev + 10, "config": "invalid" })),
        )
        .await;
    assert_eq!(status, 409);
    assert_eq!(prod_conflict["error"]["code"], "http_error");
    assert_eq!(
        prod_conflict["error"]["message"],
        "Tools changed elsewhere. Reload before saving."
    );

    let (status, _, an_list) = srv.json_req(Method::GET, "/api/analysis", &[], None).await;
    assert_eq!(status, 200);
    assert!(an_list["rows"].is_array());

    let (status, _, j_list) = srv.json_req(Method::GET, "/api/journeys", &[], None).await;
    assert_eq!(status, 200);
    assert!(j_list["journeys"].is_array());

    // 7. POST /api/records/{id}/fixture checks 404 before body validation & creates 201 on valid record
    let (status, _, fix_nf) = srv
        .json_req(
            Method::POST,
            "/api/records/missing/fixture",
            &[],
            Some(json!({ "bad": 1 })),
        )
        .await;
    assert_eq!(status, 404);
    assert_eq!(fix_nf["error"]["code"], "http_error");

    // 8. Codecs GET, PUT, POST /api/codecs/{id}/key, POST /api/records/{id}/decode, POST /api/records/{id}/fixture (201)
    let aes_codec = CodecProfile {
        id: "aes-exh".to_string(),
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
    let raw_key = [b'x'; 16];
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(raw_key);
    let cipher =
        streamglass_core::transform(&aes_codec, "hello-exh", Some(&raw_key), true).unwrap();
    let mut dec_rec = make_record("rec-dec-exh", "https://api.example.test/dec-exh", 99.0, 0);
    dec_rec.response.as_mut().unwrap().body = cipher;
    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(dec_rec).unwrap();
    }

    let (status, _, _) = srv
        .json_req(Method::PUT, "/api/codecs", &[], Some(json!([aes_codec])))
        .await;
    assert_eq!(status, 200);

    let (status, _, key_res) = srv
        .json_req(
            Method::POST,
            "/api/codecs/aes-exh/key",
            &[],
            Some(json!({ "key": key_b64 })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(key_res["configured"], true);

    let (status, _, dec_res) = srv
        .json_req(
            Method::POST,
            "/api/records/rec-dec-exh/decode",
            &[],
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(dec_res["body"], "hello-exh");

    let (status, _, fix_ok) = srv
        .json_req(
            Method::POST,
            "/api/records/rec-dec-exh/fixture",
            &[],
            Some(json!({ "name": "Exh Fixture" })),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(fix_ok["enabled"], false);

    let (status, _, codecs_list) = srv.json_req(Method::GET, "/api/codecs", &[], None).await;
    assert_eq!(status, 200);
    assert!(codecs_list.is_array());

    let (status, _, codecs_bad) = srv
        .json_req(
            Method::PUT,
            "/api/codecs",
            &[],
            Some(json!([{
                "id": "c1",
                "name": "C1",
                "enabled": true,
                "pattern": "*",
                "kind": "base64",
                "bundleId": null
            }])),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(codecs_bad["error"]["code"], "invalid_request");

    // 9. GET /api/records/{id}/events & GET /api/records/{id}/analysis 404 contracts
    let (status, _, ev_nf) = srv
        .json_req(Method::GET, "/api/records/missing/events", &[], None)
        .await;
    assert_eq!(status, 404);
    assert_eq!(ev_nf["error"]["code"], "http_error");

    let (status, _, an_nf) = srv
        .json_req(Method::GET, "/api/records/missing/analysis", &[], None)
        .await;
    assert_eq!(status, 404);
    assert_eq!(an_nf["error"]["code"], "http_error");

    // Seed MapLocalRule directly to exercise MapLocalRule import compile check cleanly
    let _ = MapLocalRule {
        id: "ml-check".to_string(),
        name: "Check".to_string(),
        enabled: false,
        method: "GET".to_string(),
        pattern: "*".to_string(),
        status_code: 200,
        headers: vec![],
        body_base64: "".to_string(),
        file_name: None,
        event_delays_ms: None,
    };

    srv.state.proxy.stop(Some("test complete")).await;
}

#[tokio::test]
async fn export_include_metadata_and_rules_import_contracts() {
    let srv = TestServer::start().await;

    let mut rec_plain = make_record("rec-plain", "https://api.example.test/plain", 10.0, 2);
    rec_plain.response.as_mut().unwrap().body = "plain-text-body".to_string();
    {
        let mut guard = srv.state.engine.lock();
        guard.save_record(rec_plain).unwrap();
    }

    // Default body-only export: non-JSON response exports as .txt text/plain
    let (status, hdrs, resp_txt) = srv
        .req(
            Method::GET,
            "/api/export/rec-plain?format=response",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    let disposition = hdrs.get("content-disposition").unwrap().to_str().unwrap();
    assert!(
        disposition.starts_with("attachment; filename=\"1_"),
        "{disposition}"
    );
    assert!(
        disposition.ends_with("_plain_response.txt\""),
        "{disposition}"
    );
    assert_eq!(
        String::from_utf8(resp_txt.to_vec()).unwrap(),
        "plain-text-body"
    );

    // Non-bool exportIncludeMetadata is rejected
    let (status, _, bad_set) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "exportIncludeMetadata": "yes" })),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad_set["error"]["code"], "invalid_request");

    // Enable exportIncludeMetadata
    let (status, _, ok_set) = srv
        .json_req(
            Method::PUT,
            "/api/settings",
            &[],
            Some(json!({ "exportIncludeMetadata": true })),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(ok_set["exportIncludeMetadata"], true);

    let (status, _, meta_req_bytes) = srv
        .req(
            Method::GET,
            "/api/export/rec-plain?format=request",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    let meta_req: Value = serde_json::from_slice(&meta_req_bytes).unwrap();
    assert_eq!(meta_req["method"], "POST");
    assert_eq!(meta_req["body"], json!({ "searchId": "search-99" }));

    let (status, _, meta_ev_bytes) = srv
        .req(
            Method::GET,
            "/api/export/rec-plain?format=events",
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    let meta_ev: Value = serde_json::from_slice(&meta_ev_bytes).unwrap();
    assert!(meta_ev[0]["rawBase64"].is_string());
    assert_eq!(meta_ev[0]["data"], json!({ "n": 0 }));

    // POST /api/rules/import appends disabled top-level rules and advances revision
    let (status, _, imported) = srv
        .json_req(
            Method::POST,
            "/api/rules/import",
            &[],
            Some(json!([{
                "format": "streamglass-rules",
                "version": 1,
                "rules": [
                    {
                        "name": "Shared BP",
                        "pattern": "*shared*",
                        "method": "POST",
                        "stages": ["request", "response"],
                        "breakpoint": true,
                        "script": ""
                    },
                    {
                        "name": "Shared Script",
                        "pattern": "*script*",
                        "method": "*",
                        "stages": ["response"],
                        "breakpoint": false,
                        "script": "function onResponse(r) { return r; }"
                    }
                ]
            }])),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(imported, json!({ "breakpoints": 1, "scripts": 1 }));

    let (_, _, rules_state) = srv.json_req(Method::GET, "/api/rules", &[], None).await;
    assert_eq!(rules_state["revision"], 1);
    assert_eq!(rules_state["rules"].as_array().unwrap().len(), 2);
    assert_eq!(rules_state["rules"][0]["enabled"], false);
    assert_eq!(rules_state["rules"][1]["enabled"], false);

    // Invalid bundle rejected with 400 without changing rules
    let (status, _, bad_imp) = srv
        .json_req(
            Method::POST,
            "/api/rules/import",
            &[],
            Some(json!([{ "format": "wrong", "version": 1, "rules": [] }])),
        )
        .await;
    assert_eq!(status, 400);
    assert_eq!(bad_imp["error"]["code"], "invalid_request");

    srv.state.proxy.stop(Some("test complete")).await;
}
