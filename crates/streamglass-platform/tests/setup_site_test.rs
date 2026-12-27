use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use http_body_util::BodyExt;
use hyper::Request;
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use streamglass_platform::setup_site::{
    SetupHandler, SetupRequest, SetupSite, build_mobile_config, build_pac, build_setup_page,
    certificate_fingerprint, default_setup_port, generate_qr_matrix, generate_qr_svg,
    parse_public_certificate,
};
use tokio::net::TcpStream;

const DER_BYTES: &[u8] = b"synthetic-certificate-bytes-for-tests";

fn sample_pem() -> String {
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        BASE64.encode(DER_BYTES)
    )
}

fn make_handler(
    pem_result: Result<String, String>,
    addresses: Vec<String>,
) -> impl Fn(
    SetupRequest,
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = streamglass_platform::setup_site::SetupResponse> + Send>,
> {
    let handler = Arc::new(SetupHandler::new(
        Arc::new(move || {
            let res = pem_result.clone();
            Box::pin(async move { res.map_err(streamglass_platform::PlatformError::Command) })
        }),
        Arc::new(move || addresses.clone()),
        Arc::new(|| 9090),
        Arc::new(|| 9091),
    ));
    move |mut req: SetupRequest| {
        let h = Arc::clone(&handler);
        if req.host_header.is_none() {
            req.host_header = Some("192.168.1.20:9091".to_string());
        }
        Box::pin(async move { h.handle(req).await })
    }
}

#[tokio::test]
async fn serves_the_setup_page_with_proxy_details_only() {
    let handle = make_handler(
        Ok(sample_pem()),
        vec!["192.168.1.20".into(), "10.0.0.5".into()],
    );
    let response = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(response.status, 200);
    assert!(response.headers["Content-Type"].starts_with("text/html"));
    let body = response.body_text();
    assert!(body.contains("192.168.1.20"));
    assert!(body.contains("http://192.168.1.20:9091/proxy.pac"));
    assert_eq!(response.headers["X-Content-Type-Options"], "nosniff");
}

#[tokio::test]
async fn answers_only_requests_addressed_to_a_lan_address_of_this_mac() {
    let handle = make_handler(
        Ok(sample_pem()),
        vec!["192.168.1.20".into(), "10.0.0.5".into()],
    );
    let r1 = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/proxy.pac".into()),
        host_header: Some("10.0.0.5:9091".into()),
        ..Default::default()
    })
    .await;
    assert!(r1.body_text().contains("PROXY 10.0.0.5:9090; DIRECT"));

    let r2 = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/proxy.pac".into()),
        host_header: Some("10.0.0.5".into()),
        ..Default::default()
    })
    .await;
    assert!(r2.body_text().contains("PROXY 10.0.0.5:9090; DIRECT"));

    let bad_hosts = [
        Some("evil.example"),
        Some("evil.example:9091"),
        Some("192.168.1.21:9091"),
        Some("192.168.1.20:9092"),
        Some("127.0.0.1:9091"),
        Some("192.168.1.20.evil.example"),
        None,
    ];
    for host_header in bad_hosts {
        for url in ["/", "/proxy.pac", "/cert.pem"] {
            let h = Arc::new(SetupHandler::new(
                Arc::new(|| Box::pin(async { Ok(sample_pem()) })),
                Arc::new(|| vec!["192.168.1.20".into(), "10.0.0.5".into()]),
                Arc::new(|| 9090),
                Arc::new(|| 9091),
            ));
            let res = h
                .handle(SetupRequest {
                    method: "GET".into(),
                    url: Some(url.into()),
                    host_header: host_header.map(str::to_string),
                    ..Default::default()
                })
                .await;
            assert_eq!(res.status, 421, "{host_header:?} {url}");
            let txt = res.body_text();
            assert!(!txt.contains("PROXY") && !txt.contains("CERTIFICATE"));
        }
    }
}

#[tokio::test]
async fn setup_page_shows_the_certificate_sha256_fingerprint() {
    let digest = Sha256::digest(DER_BYTES);
    let fingerprint = digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":");
    let parsed = parse_public_certificate(&sample_pem()).unwrap();
    assert_eq!(certificate_fingerprint(&parsed), fingerprint);

    let handle = make_handler(Ok(sample_pem()), vec!["192.168.1.20".into()]);
    let res = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/".into()),
        ..Default::default()
    })
    .await;
    assert!(res.body_text().contains(&fingerprint));

    let missing_handle = make_handler(Err("not ready".into()), vec!["192.168.1.20".into()]);
    let missing = missing_handle(SetupRequest {
        method: "GET".into(),
        url: Some("/".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(missing.status, 200);
    assert!(!missing.body_text().contains("Certificate SHA-256"));
}

#[tokio::test]
async fn serves_public_certificate_in_pem_and_der_forms() {
    let handle = make_handler(Ok(sample_pem()), vec!["192.168.1.20".into()]);
    let crt = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/cert.crt".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(crt.headers["Content-Type"], "application/x-x509-ca-cert");
    assert_eq!(crt.body, DER_BYTES);

    let dot_pem = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/cert.pem".into()),
        ..Default::default()
    })
    .await;
    assert!(dot_pem.body_text().contains("BEGIN CERTIFICATE"));
}

#[tokio::test]
async fn mobileconfig_carries_only_the_certificate_payload() {
    let handle = make_handler(Ok(sample_pem()), vec!["192.168.1.20".into()]);
    let res = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/streamglass.mobileconfig".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(
        res.headers["Content-Type"],
        "application/x-apple-aspen-config"
    );
    let text = res.body_text();
    let matches: Vec<_> = text.match_indices("<string>com.apple.").collect();
    assert_eq!(matches.len(), 1);
    assert!(text.contains("com.apple.security.root"));
    let stripped: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(stripped.contains(&BASE64.encode(DER_BYTES)));
    let parsed = parse_public_certificate(&sample_pem()).unwrap();
    assert_eq!(build_mobile_config(&parsed), build_mobile_config(&parsed));
}

#[tokio::test]
async fn never_serves_a_private_key() {
    let tainted = format!(
        "{}-----BEGIN PRIVATE KEY-----\nsecret\n-----END PRIVATE KEY-----\n",
        sample_pem()
    );
    let handle = make_handler(Ok(tainted), vec!["192.168.1.20".into()]);
    for url in ["/cert.pem", "/cert.crt", "/streamglass.mobileconfig"] {
        let res = handle(SetupRequest {
            method: "GET".into(),
            url: Some(url.into()),
            ..Default::default()
        })
        .await;
        assert_eq!(res.status, 503);
        let txt = res.body_text();
        assert!(!txt.contains("secret") && !txt.contains("PRIVATE"));
    }
}

#[tokio::test]
async fn allows_only_get_and_head_and_rejects_traversal_and_unknown_paths() {
    let handle = make_handler(Ok(sample_pem()), vec!["192.168.1.20".into()]);
    for method in ["POST", "PUT", "DELETE", "OPTIONS"] {
        let res = handle(SetupRequest {
            method: method.into(),
            url: Some("/".into()),
            ..Default::default()
        })
        .await;
        assert_eq!(res.status, 405);
    }
    let head = handle(SetupRequest {
        method: "HEAD".into(),
        url: Some("/".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(head.status, 200);

    let long_url = format!("/{}", "a".repeat(300));
    let bad_urls = [
        "/../etc/passwd",
        "/%2e%2e/secret",
        "//evil/",
        "/cert.pem/..",
        "/mitmproxy-ca.pem",
        "/cert.pem%00",
        "x",
        &long_url,
        "/api/state",
    ];
    for url in bad_urls {
        let res = handle(SetupRequest {
            method: "GET".into(),
            url: Some(url.into()),
            ..Default::default()
        })
        .await;
        assert_eq!(res.status, 404, "{url}");
    }
}

#[test]
fn pac_rejects_invalid_addresses() {
    assert!(build_pac("1.2.3.4; evil", 9090).is_err());
    assert!(build_pac("1.2.3.4", 0).is_err());
    assert!(
        build_pac("1.2.3.4", 9090)
            .unwrap()
            .contains("\"PROXY 1.2.3.4:9090; DIRECT\"")
    );
}

#[tokio::test]
async fn refuses_every_request_when_there_is_no_lan_address() {
    let handle = make_handler(Ok(sample_pem()), Vec::new());
    let res = handle(SetupRequest {
        method: "GET".into(),
        url: Some("/".into()),
        ..Default::default()
    })
    .await;
    assert_eq!(res.status, 421);
}

#[tokio::test]
async fn site_starts_only_when_enabled_and_stops_otherwise() {
    // Pick an ephemeral port by binding then closing, or test port 0 / explicit port.
    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let test_port = probe.local_addr().unwrap().port();
    drop(probe);

    let handler = Arc::new(SetupHandler::new(
        Arc::new(|| Box::pin(async { Ok(sample_pem()) })),
        Arc::new(|| vec!["127.0.0.1".into()]),
        Arc::new(|| 9090),
        Arc::new(move || test_port),
    ));
    let site = SetupSite::new(handler, "127.0.0.1");
    site.sync(false, 0).await;
    assert!(!site.status().running);

    site.sync(true, test_port).await;
    let status = site.status();
    assert!(status.running, "error: {}", status.error);
    let port = status.port.unwrap();

    // Send real loopback HTTP request to verify Axum adapter works end-to-end.
    let stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method("GET")
        .uri("/proxy.pac")
        .header("Host", format!("127.0.0.1:{port}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let res = sender.send_request(req).await.unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let body_bytes = res.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body_bytes).contains("PROXY 127.0.0.1:9090; DIRECT"));

    let post_req = Request::builder()
        .method("POST")
        .uri("/")
        .header("Host", format!("127.0.0.1:{port}"))
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .unwrap();
    let post_res = sender.send_request(post_req).await.unwrap();
    assert_eq!(post_res.status().as_u16(), 405);

    site.sync(false, port).await;
    assert!(!site.status().running);
    site.close().await;
}

#[test]
fn setup_page_opens_the_android_tab_for_android_browsers_and_iphone_otherwise() {
    assert!(
        build_setup_page("192.168.1.20", 9090, 9091, "android", "")
            .contains("id=\"os-android\" checked")
    );
    assert!(
        build_setup_page("192.168.1.20", 9090, 9091, "ios", "").contains("id=\"os-ios\" checked")
    );
    assert!(
        build_setup_page("192.168.1.20", 9090, 9091, "ios", "")
            .contains("Certificate Trust Settings")
    );
}

#[test]
fn default_setup_port_follows_proxy_port_skipping_dev_server_ports() {
    assert_eq!(default_setup_port(9090), 9091);
    assert_eq!(default_setup_port(8080), 8082);
    assert_eq!(default_setup_port(7999), 8001);
    assert_eq!(default_setup_port(18999), 19003);
    assert_eq!(default_setup_port(65535), 65534);
}

#[test]
fn qr_matrix_and_svg_generation() {
    let matrix = generate_qr_matrix("http://192.168.1.20:9091").unwrap();
    assert!(matrix.width >= 21);
    assert_eq!(matrix.modules.len(), matrix.width * matrix.width);
    let svg = generate_qr_svg("WIFI:T:ADB;S:streamglass-abc;P:secret;;").unwrap();
    assert!(svg.starts_with("<svg "));
    assert!(svg.contains("</svg>"));
}

#[tokio::test]
async fn a_phone_holding_a_connection_open_does_not_delay_closing() {
    use tokio::io::AsyncWriteExt as _;

    let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let handler = Arc::new(SetupHandler::new(
        Arc::new(|| Box::pin(async { Ok(sample_pem()) })),
        Arc::new(|| vec!["127.0.0.1".into()]),
        Arc::new(|| 9090),
        Arc::new(move || port),
    ));
    let site = SetupSite::new(handler, "127.0.0.1");
    site.sync(true, port).await;
    let mut phone = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    // Half a request: the server keeps waiting for the rest.
    phone
        .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 10\r\n")
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    tokio::time::timeout(std::time::Duration::from_secs(5), site.close())
        .await
        .expect("closing is bounded");
    assert!(!site.status().running);
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
}
