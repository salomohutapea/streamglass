//! Read-only phone setup HTTP server, `.mobileconfig`, PAC, and QR generator
//! (`setup-site.mjs` 1-to-1 port).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::response::Response;
use parking_lot::Mutex;
use qrcode::{Color, QrCode};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::cert;
use crate::runner::PlatformError;

pub use crate::cert::{PublicCertificate, certificate_fingerprint, parse_public_certificate};

const MAX_URL: usize = 256;
/// How long open setup-page connections may take to finish when the page stops.
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Ports commonly used by local dev servers (Metro, Expo, Vite, webpack, Rails, Flask, Jupyter).
pub const DEV_SERVER_PORTS: [u16; 14] = [
    3000, 3001, 4200, 5000, 5173, 7000, 8000, 8080, 8081, 8888, 19000, 19001, 19002, 19006,
];

static VALID_HOST_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,3}\.){3}\d{1,3}$").expect("valid dotted-quad regex"));
static HOST_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([\d.]+)(?::(\d{1,5}))?$").expect("valid host header regex"));
static BAD_URL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.\.|%|\\").expect("valid bad url regex"));
static ANDROID_UA_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)android").expect("valid android ua regex"));

/// Return true if `port` is reserved for common local dev servers.
#[must_use]
pub fn is_dev_server_port(port: u16) -> bool {
    DEV_SERVER_PORTS.contains(&port)
}

/// Choose the default setup-site port after `proxy_port`, skipping common dev-server ports.
#[must_use]
pub fn default_setup_port(proxy_port: u16) -> u16 {
    let dev: HashSet<u16> = DEV_SERVER_PORTS.into_iter().collect();
    if let Some(start) = proxy_port.checked_add(1) {
        for port in start..=u16::MAX {
            if !dev.contains(&port) {
                return port;
            }
        }
    }
    for port in (1024..proxy_port).rev() {
        if !dev.contains(&port) {
            return port;
        }
    }
    proxy_port.saturating_add(1)
}

fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn valid_host(value: &str) -> bool {
    VALID_HOST_RE.is_match(value)
}

fn valid_port(value: u16) -> bool {
    value >= 1
}

fn uuid_from(seed: &str, label: &str) -> String {
    let h = cert::sha256_hex_lower(format!("{label}:{seed}").as_bytes());
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
    .to_uppercase()
}

/// Build the PAC script pointing to `host:port`.
pub fn build_pac(host: &str, port: u16) -> Result<String, PlatformError> {
    if !valid_host(host) || !valid_port(port) {
        return Err(PlatformError::InvalidInput(
            "Invalid proxy address".to_string(),
        ));
    }
    Ok(format!(
        "function FindProxyForURL(url, host) {{\n  return \"PROXY {host}:{port}; DIRECT\";\n}}\n"
    ))
}

/// Build the Apple `.mobileconfig` plist XML carrying only the public root CA certificate.
#[must_use]
pub fn build_mobile_config(certificate: &PublicCertificate) -> String {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    let der = &certificate.der;
    let seed = cert::sha256_hex_lower(der);
    let b64 = STANDARD.encode(der);
    let data = cert::wrap_64(&b64, "\n\t\t\t");
    let cert_uuid = uuid_from(&seed, "cert");
    let profile_uuid = uuid_from(&seed, "profile");
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
            "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
            "<plist version=\"1.0\">\n",
            "<dict>\n",
            "\t<key>PayloadContent</key>\n",
            "\t<array>\n",
            "\t\t<dict>\n",
            "\t\t\t<key>PayloadCertificateFileName</key>\n",
            "\t\t\t<string>streamglass-ca.cer</string>\n",
            "\t\t\t<key>PayloadContent</key>\n",
            "\t\t\t<data>\n",
            "\t\t\t{data}\n",
            "\t\t\t</data>\n",
            "\t\t\t<key>PayloadDescription</key>\n",
            "\t\t\t<string>Streamglass root certificate (public certificate only)</string>\n",
            "\t\t\t<key>PayloadDisplayName</key>\n",
            "\t\t\t<string>Streamglass CA</string>\n",
            "\t\t\t<key>PayloadIdentifier</key>\n",
            "\t\t\t<string>app.streamglass.ca.cert</string>\n",
            "\t\t\t<key>PayloadType</key>\n",
            "\t\t\t<string>com.apple.security.root</string>\n",
            "\t\t\t<key>PayloadUUID</key>\n",
            "\t\t\t<string>{cert_uuid}</string>\n",
            "\t\t\t<key>PayloadVersion</key>\n",
            "\t\t\t<integer>1</integer>\n",
            "\t\t</dict>\n",
            "\t</array>\n",
            "\t<key>PayloadDescription</key>\n",
            "\t<string>Installs the Streamglass root certificate. ",
            "Remove it when you finish debugging.</string>\n",
            "\t<key>PayloadDisplayName</key>\n",
            "\t<string>Streamglass CA</string>\n",
            "\t<key>PayloadIdentifier</key>\n",
            "\t<string>app.streamglass.ca</string>\n",
            "\t<key>PayloadRemovalDisallowed</key>\n",
            "\t<false/>\n",
            "\t<key>PayloadType</key>\n",
            "\t<string>Configuration</string>\n",
            "\t<key>PayloadUUID</key>\n",
            "\t<string>{profile_uuid}</string>\n",
            "\t<key>PayloadVersion</key>\n",
            "\t<integer>1</integer>\n",
            "</dict>\n",
            "</plist>\n",
        ),
        data = data,
        cert_uuid = cert_uuid,
        profile_uuid = profile_uuid,
    )
}

const SETUP_PAGE_CSS: &str = concat!(
    ":root{--bg:#0f1012;--panel:#121316;--raised:#17181b;--line:#24262c;",
    "--text:#d7d9dd;--muted:#80858e;--accent:#6b8bff;--on-accent:#fff;",
    "--warn:#e8a23d;--ok:#3ecf8e}",
    "@media(prefers-color-scheme:light){:root{--bg:#f5f5f7;--panel:#fff;",
    "--raised:#f1f1f4;--line:#e3e3e8;--text:#1f2024;--muted:#6b6f78;",
    "--accent:#3f5fe0;--warn:#a8680f;--ok:#188a5a}}",
    "*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--text);",
    "font:15px/1.5 -apple-system,BlinkMacSystemFont,system-ui,sans-serif;",
    "-webkit-text-size-adjust:100%}",
    "main{max-width:32rem;margin:0 auto;padding:28px 16px 40px}",
    "header{display:flex;align-items:center;gap:12px;margin-bottom:20px}",
    ".mark{width:40px;height:40px;border-radius:11px;",
    "background:linear-gradient(135deg,#213a56,#0b1729);display:grid;place-items:center;",
    "color:#b8f5ff;font-weight:800;font-size:20px;box-shadow:0 6px 18px #0004}",
    "h1{font-size:19px;margin:0;font-weight:650}",
    "header p{margin:2px 0 0;color:var(--muted);font-size:13px}",
    ".card{background:var(--panel);border:1px solid var(--line);border-radius:12px;",
    "padding:14px 16px;margin:12px 0}",
    ".kv{display:grid;grid-template-columns:auto 1fr;gap:6px 14px;font-size:13px}",
    ".kv dt{color:var(--muted)}.kv dd{margin:0}",
    "code{font:13px ui-monospace,SFMono-Regular,Menlo,monospace;background:var(--raised);",
    "border:1px solid var(--line);border-radius:6px;padding:1px 6px;user-select:all;",
    "-webkit-user-select:all;word-break:break-all}",
    ".tabs{display:grid;grid-template-columns:1fr 1fr;gap:4px;background:var(--raised);",
    "border:1px solid var(--line);border-radius:10px;padding:3px;margin:20px 0 6px}",
    ".tabs label{text-align:center;padding:8px;border-radius:8px;font-weight:600;",
    "font-size:14px;color:var(--muted);cursor:pointer}",
    "input[name=os]{position:absolute;opacity:0;pointer-events:none}",
    "#os-ios:checked~.tabs label[for=os-ios],",
    "#os-android:checked~.tabs label[for=os-android]{background:var(--panel);",
    "color:var(--text);box-shadow:0 1px 3px #0003}",
    ".panel{display:none}#os-ios:checked~.p-ios,#os-android:checked~.p-android{display:block}",
    "ol{list-style:none;margin:0;padding:0}",
    ".step{display:flex;gap:12px;padding:14px 0;border-bottom:1px solid var(--line)}",
    ".step:last-child{border-bottom:0}",
    ".n{flex:none;width:24px;height:24px;border-radius:50%;background:var(--raised);",
    "border:1px solid var(--line);display:grid;place-items:center;font-size:12px;",
    "font-weight:700;color:var(--muted)}",
    ".kv code.fp{white-space:normal;word-break:break-all;font-size:11px}",
    ".step>div{flex:1;min-width:0}.step p{margin:0}",
    ".step code{white-space:nowrap;word-break:normal}",
    ".step small{display:block;color:var(--muted);font-size:13px;margin-top:4px}",
    ".btn{display:block;margin-top:10px;padding:12px 14px;background:var(--accent);",
    "color:var(--on-accent);text-decoration:none;border-radius:10px;text-align:center;",
    "font-weight:600}",
    ".must{margin:4px -10px;padding:12px 10px;",
    "border:1px solid color-mix(in srgb,var(--warn) 55%,transparent);",
    "background:color-mix(in srgb,var(--warn) 12%,transparent);border-radius:10px}",
    ".must .n{background:var(--warn);border-color:var(--warn);color:#fff}",
    ".tag{display:inline-block;font-size:11px;font-weight:700;letter-spacing:.04em;",
    "text-transform:uppercase;color:var(--warn);margin-bottom:2px}",
    ".files{display:flex;gap:8px;flex-wrap:wrap;font-size:13px}",
    ".files a{color:var(--accent);text-decoration:none;border:1px solid var(--line);",
    "border-radius:8px;padding:6px 10px;background:var(--panel)}",
    ".note{color:var(--muted);font-size:12px;margin-top:18px}",
);

/// Build the static HTML setup instruction page.
#[must_use]
pub fn build_setup_page(
    host: &str,
    port: u16,
    setup_port: u16,
    platform: &str,
    fingerprint: &str,
) -> String {
    let h = escape_xml(host);
    let pac = format!("http://{h}:{setup_port}/proxy.pac");
    let android = platform == "android";
    let step = |n: u8, body: &str, extra: &str| {
        format!("<li class=\"step{extra}\"><span class=\"n\">{n}</span><div>{body}</div></li>")
    };
    let fp_html = if fingerprint.is_empty() {
        String::new()
    } else {
        format!(
            "<dt>Certificate SHA-256</dt><dd><code class=\"fp\">{}</code></dd>",
            escape_xml(fingerprint)
        )
    };
    let ios_checked = if android { "" } else { " checked" };
    let android_checked = if android { " checked" } else { "" };

    let ios_step_1 = format!(
        concat!(
            "<p>Set the Wi-Fi proxy</p>",
            "<small>Settings → Wi-Fi → ⓘ next to your network → Configure Proxy → Manual. ",
            "Server <code>{h}</code>, port <code>{port}</code>. ",
            "Or choose Automatic with the PAC address.</small>"
        ),
        h = h,
        port = port,
    );
    let ios_step_4 = concat!(
        "<span class=\"tag\">Required · easy to miss</span><p>Turn on full trust</p>",
        "<small>Settings → General → About → <b>Certificate Trust Settings</b> → ",
        "turn on Streamglass. Installing the profile alone is not enough. ",
        "Then reopen your app.</small>"
    );
    let ios_steps = [
        step(1, &ios_step_1, ""),
        step(
            2,
            "<p>Download the profile</p><a class=\"btn\" href=\"/streamglass.mobileconfig\">\
             Download iOS profile</a>",
            "",
        ),
        step(
            3,
            "<p>Install it</p><small>Settings → Profile Downloaded → Install.</small>",
            "",
        ),
        step(4, ios_step_4, " must"),
    ]
    .join("\n");

    let android_step_1 = format!(
        concat!(
            "<p>Set the Wi-Fi proxy</p>",
            "<small>Settings → Wi-Fi → edit your network → Proxy → Manual. ",
            "Host <code>{h}</code>, port <code>{port}</code>. ",
            "Or choose Proxy Auto-Config with the PAC address.</small>"
        ),
        h = h,
        port = port,
    );
    let android_step_3 = concat!(
        "<p>Install it as a CA certificate</p>",
        "<small>Settings → Security → Encryption &amp; credentials → ",
        "Install a certificate → CA certificate, then pick the downloaded file.</small>"
    );
    let android_step_4 = concat!(
        "<span class=\"tag\">Required for apps</span>",
        "<p>Let your app trust user certificates</p>",
        "<small>Android 7+ apps ignore user CAs unless a debug build adds a ",
        "Network Security Configuration with ",
        "<code>&lt;certificates src=\"user\"/&gt;</code>. ",
        "Pinned apps cannot be inspected.</small>"
    );
    let android_steps = [
        step(1, &android_step_1, ""),
        step(
            2,
            "<p>Download the certificate</p><a class=\"btn\" href=\"/cert.crt\">\
             Download certificate</a>",
            "",
        ),
        step(3, android_step_3, ""),
        step(4, android_step_4, " must"),
    ]
    .join("\n");

    format!(
        concat!(
            "<!doctype html>\n",
            "<html lang=\"en\"><head><meta charset=\"utf-8\">",
            "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">",
            "<meta name=\"color-scheme\" content=\"dark light\">",
            "<title>Streamglass setup</title>\n",
            "<style>\n{css}\n</style></head><body><main>\n",
            "<header><div class=\"mark\">S</div><div><h1>Streamglass setup</h1>",
            "<p>Route this device through your Mac and trust its certificate.</p>",
            "</div></header>\n",
            "<section class=\"card\"><dl class=\"kv\">",
            "<dt>Proxy server</dt><dd><code>{h}</code></dd>",
            "<dt>Port</dt><dd><code>{port}</code></dd>",
            "<dt>Auto proxy (PAC)</dt><dd><code>{pac}</code></dd>",
            "{fp_html}</dl></section>\n",
            "<input type=\"radio\" name=\"os\" id=\"os-ios\"{ios_checked}>",
            "<input type=\"radio\" name=\"os\" id=\"os-android\"{android_checked}>\n",
            "<div class=\"tabs\" role=\"tablist\">",
            "<label for=\"os-ios\">iPhone / iPad</label>",
            "<label for=\"os-android\">Android</label></div>\n",
            "<section class=\"panel p-ios card\"><ol>\n{ios_steps}\n</ol></section>\n",
            "<section class=\"panel p-android card\"><ol>\n{android_steps}\n</ol></section>\n",
            "<div class=\"files\"><a href=\"/cert.pem\">cert.pem</a>",
            "<a href=\"/cert.crt\">cert.crt</a>",
            "<a href=\"/proxy.pac\">proxy.pac</a></div>\n",
            "<p class=\"note\">This page only serves the public Streamglass certificate. ",
            "Before trusting it, check that the SHA-256 fingerprint above matches the one shown ",
            "in Streamglass on your Mac. Remove the proxy setting and the certificate when you ",
            "finish.</p>\n",
            "</main></body></html>\n",
        ),
        css = SETUP_PAGE_CSS,
        h = h,
        port = port,
        pac = pac,
        fp_html = fp_html,
        ios_checked = ios_checked,
        android_checked = android_checked,
        ios_steps = ios_steps,
        android_steps = android_steps,
    )
}

/// Generated QR code module matrix (`width * width` row-major booleans).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    pub width: usize,
    pub modules: Vec<bool>,
}

/// Generate a QR code matrix for a setup URL or wireless ADB pairing string.
pub fn generate_qr_matrix(data: &str) -> Result<QrMatrix, PlatformError> {
    let code =
        QrCode::new(data.as_bytes()).map_err(|e| PlatformError::InvalidInput(e.to_string()))?;
    let width = code.width();
    let modules = code
        .into_colors()
        .into_iter()
        .map(|c| c == Color::Dark)
        .collect();
    Ok(QrMatrix { width, modules })
}

/// Generate an SVG representation of a QR code for `data` with a 4-module quiet zone.
pub fn generate_qr_svg(data: &str) -> Result<String, PlatformError> {
    use std::fmt::Write;

    let matrix = generate_qr_matrix(data)?;
    let quiet = 4usize;
    let dim = matrix.width + quiet * 2;
    let mut path_data = String::new();
    for y in 0..matrix.width {
        for x in 0..matrix.width {
            if matrix.modules[y * matrix.width + x] {
                let _ = write!(path_data, "M{},{}h1v1h-1z", x + quiet, y + quiet);
            }
        }
    }
    Ok(format!(
        concat!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {dim} {dim}\" ",
            "shape-rendering=\"crispEdges\">",
            "<rect width=\"{dim}\" height=\"{dim}\" fill=\"#ffffff\"/>",
            "<path d=\"{path_data}\" fill=\"#000000\"/></svg>"
        ),
        dim = dim,
        path_data = path_data,
    ))
}

/// Sanitized HTTP request inputs passed to [`SetupHandler`].
#[derive(Debug, Clone, Default)]
pub struct SetupRequest {
    pub method: String,
    pub url: Option<String>,
    pub host_header: Option<String>,
    pub user_agent: Option<String>,
}

/// HTTP response returned by [`SetupHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl SetupResponse {
    /// Decode the response body as lossy UTF-8 text.
    #[must_use]
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn build_response(
    status: u16,
    content_type: &str,
    body: Vec<u8>,
    extra: &[(&str, &str)],
) -> SetupResponse {
    let mut headers = HashMap::new();
    headers.insert("Cache-Control".to_string(), "no-store".to_string());
    headers.insert("X-Content-Type-Options".to_string(), "nosniff".to_string());
    headers.insert(
        "Content-Security-Policy".to_string(),
        "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"
            .to_string(),
    );
    headers.insert("Referrer-Policy".to_string(), "no-referrer".to_string());
    headers.insert("Content-Type".to_string(), content_type.to_string());
    headers.insert("Content-Length".to_string(), body.len().to_string());
    for (k, v) in extra {
        headers.insert((*k).to_string(), (*v).to_string());
    }
    SetupResponse {
        status,
        headers,
        body,
    }
}

/// Boxed future resolving to the public root CA PEM string.
pub type CertReadFuture = Pin<Box<dyn Future<Output = Result<String, PlatformError>> + Send>>;

/// Pure request handler implementing strict Host, URL, and certificate checks.
pub struct SetupHandler {
    read_certificate: Arc<dyn Fn() -> CertReadFuture + Send + Sync>,
    get_addresses: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    get_proxy_port: Arc<dyn Fn() -> u16 + Send + Sync>,
    get_setup_port: Arc<dyn Fn() -> u16 + Send + Sync>,
}

impl fmt::Debug for SetupHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupHandler")
            .field("proxy_port", &(self.get_proxy_port)())
            .field("setup_port", &(self.get_setup_port)())
            .finish()
    }
}

impl SetupHandler {
    /// Construct a [`SetupHandler`] from certificate, LAN address, and port callbacks.
    #[must_use]
    pub fn new(
        read_certificate: Arc<dyn Fn() -> CertReadFuture + Send + Sync>,
        get_addresses: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
        get_proxy_port: Arc<dyn Fn() -> u16 + Send + Sync>,
        get_setup_port: Arc<dyn Fn() -> u16 + Send + Sync>,
    ) -> Self {
        Self {
            read_certificate,
            get_addresses,
            get_proxy_port,
            get_setup_port,
        }
    }

    /// Evaluate a single HTTP request and produce a strict security-hardened response.
    pub async fn handle(&self, req: SetupRequest) -> SetupResponse {
        if req.method != "GET" && req.method != "HEAD" {
            return build_response(
                405,
                "text/plain; charset=utf-8",
                b"Method not allowed\n".to_vec(),
                &[("Allow", "GET, HEAD")],
            );
        }

        let Some(url) = req.url.as_deref() else {
            return build_response(
                404,
                "text/plain; charset=utf-8",
                b"Not found\n".to_vec(),
                &[],
            );
        };
        if url.len() > MAX_URL
            || !url.starts_with('/')
            || url.starts_with("//")
            || BAD_URL_RE.is_match(url)
        {
            return build_response(
                404,
                "text/plain; charset=utf-8",
                b"Not found\n".to_vec(),
                &[],
            );
        }

        let pathname = url.split(['?', '#']).next().unwrap_or(url);
        let addresses: Vec<String> = (self.get_addresses)()
            .into_iter()
            .filter(|a| valid_host(a))
            .collect();

        let setup_port = (self.get_setup_port)();
        let Some(host_caps) = req
            .host_header
            .as_deref()
            .and_then(|h| HOST_HEADER_RE.captures(h))
        else {
            return build_response(
                421,
                "text/plain; charset=utf-8",
                b"Open this page using the Mac address shown in Streamglass\n".to_vec(),
                &[],
            );
        };
        let host = host_caps[1].to_string();
        let port_ok = host_caps
            .get(2)
            .is_none_or(|p| p.as_str().parse::<u16>().ok() == Some(setup_port));
        if !port_ok || !addresses.iter().any(|a| a == &host) {
            return build_response(
                421,
                "text/plain; charset=utf-8",
                b"Open this page using the Mac address shown in Streamglass\n".to_vec(),
                &[],
            );
        }

        let proxy_port = (self.get_proxy_port)();

        match pathname {
            "/" => {
                let fingerprint = match (self.read_certificate)().await {
                    Ok(pem) => parse_public_certificate(&pem)
                        .map(|c| certificate_fingerprint(&c))
                        .unwrap_or_default(),
                    Err(_) => String::new(),
                };
                let platform = if req
                    .user_agent
                    .as_deref()
                    .is_some_and(|ua| ANDROID_UA_RE.is_match(ua))
                {
                    "android"
                } else {
                    "ios"
                };
                let html = build_setup_page(&host, proxy_port, setup_port, platform, &fingerprint);
                build_response(200, "text/html; charset=utf-8", html.into_bytes(), &[])
            }
            "/proxy.pac" => match build_pac(&host, proxy_port) {
                Ok(pac) => build_response(
                    200,
                    "application/x-ns-proxy-autoconfig",
                    pac.into_bytes(),
                    &[],
                ),
                Err(_) => build_response(
                    503,
                    "text/plain; charset=utf-8",
                    b"Certificate unavailable\n".to_vec(),
                    &[],
                ),
            },
            "/cert.pem" | "/cert.crt" | "/streamglass.mobileconfig" => {
                let Ok(pem) = (self.read_certificate)().await else {
                    return build_response(
                        503,
                        "text/plain; charset=utf-8",
                        b"Certificate unavailable\n".to_vec(),
                        &[],
                    );
                };
                let Ok(cert) = parse_public_certificate(&pem) else {
                    return build_response(
                        503,
                        "text/plain; charset=utf-8",
                        b"Certificate unavailable\n".to_vec(),
                        &[],
                    );
                };
                if pathname == "/cert.pem" {
                    build_response(
                        200,
                        "application/x-pem-file",
                        cert.pem.into_bytes(),
                        &[(
                            "Content-Disposition",
                            "attachment; filename=\"streamglass-ca.pem\"",
                        )],
                    )
                } else if pathname == "/cert.crt" {
                    build_response(
                        200,
                        "application/x-x509-ca-cert",
                        cert.der,
                        &[(
                            "Content-Disposition",
                            "attachment; filename=\"streamglass-ca.crt\"",
                        )],
                    )
                } else {
                    let mobileconfig = build_mobile_config(&cert);
                    build_response(
                        200,
                        "application/x-apple-aspen-config",
                        mobileconfig.into_bytes(),
                        &[(
                            "Content-Disposition",
                            "attachment; filename=\"streamglass.mobileconfig\"",
                        )],
                    )
                }
            }
            _ => build_response(
                404,
                "text/plain; charset=utf-8",
                b"Not found\n".to_vec(),
                &[],
            ),
        }
    }
}

/// Build an Axum [`Router`] delegating all requests to [`SetupHandler`].
pub fn setup_router(handler: Arc<SetupHandler>) -> Router {
    Router::new()
        .fallback(axum_setup_handler)
        .with_state(handler)
}

async fn axum_setup_handler(
    State(handler): State<Arc<SetupHandler>>,
    req: Request<Body>,
) -> Response<Body> {
    let is_head = req.method() == Method::HEAD;
    let method = req.method().as_str().to_string();
    let url = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .or_else(|| Some(req.uri().path().to_string()));
    let host_header = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let user_agent = req
        .headers()
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let res = handler
        .handle(SetupRequest {
            method,
            url,
            host_header,
            user_agent,
        })
        .await;

    let status = StatusCode::from_u16(res.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut header_map = HeaderMap::new();
    for (k, v) in &res.headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            header_map.insert(name, val);
        }
    }
    let body = if is_head {
        Body::empty()
    } else {
        Body::from(res.body)
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = header_map;
    response
}

/// Runtime status snapshot for [`SetupSite`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupSiteStatus {
    pub running: bool,
    pub port: Option<u16>,
    pub error: String,
}

struct RunningServer {
    generation: u64,
    port: u16,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

struct SiteState {
    next_generation: u64,
    server: Option<RunningServer>,
    error: String,
}

/// Lifecycle wrapper managing the Axum setup HTTP listener (`createSetupSite` 1-to-1 port).
#[derive(Clone)]
pub struct SetupSite {
    handler: Arc<SetupHandler>,
    bind_host: String,
    sync_lock: Arc<tokio::sync::Mutex<()>>,
    state: Arc<Mutex<SiteState>>,
}

impl fmt::Debug for SetupSite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = self.status();
        f.debug_struct("SetupSite")
            .field("bind_host", &self.bind_host)
            .field("status", &status)
            .finish()
    }
}

impl SetupSite {
    /// Create a [`SetupSite`] bound to `bind_host` (listener starts on [`Self::sync`]).
    #[must_use]
    pub fn new(handler: Arc<SetupHandler>, bind_host: &str) -> Self {
        Self {
            handler,
            bind_host: bind_host.to_string(),
            sync_lock: Arc::new(tokio::sync::Mutex::new(())),
            state: Arc::new(Mutex::new(SiteState {
                next_generation: 0,
                server: None,
                error: String::new(),
            })),
        }
    }

    async fn stop_locked(&self) {
        let running = self.state.lock().server.take();
        if let Some(mut srv) = running {
            if let Some(tx) = srv.shutdown_tx.take() {
                let _ = tx.send(());
            }
            // A phone that keeps its connection open must not hold up quitting or a settings
            // change, so the page gets a moment to finish and is then closed.
            if tokio::time::timeout(STOP_TIMEOUT, &mut srv.task)
                .await
                .is_err()
            {
                srv.task.abort();
                let _ = srv.task.await;
            }
        }
    }

    async fn start_locked(&self, port: u16) {
        let addr_str = format!("{}:{port}", self.bind_host);
        let addr: SocketAddr = match addr_str.parse() {
            Ok(a) => a,
            Err(e) => {
                self.state.lock().error = e.to_string();
                return;
            }
        };
        let listener = match TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(e) => {
                let msg = if e.kind() == std::io::ErrorKind::AddrInUse {
                    format!("Setup page port {port} is in use")
                } else {
                    e.to_string()
                };
                self.state.lock().error = msg;
                return;
            }
        };
        let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);
        let router = setup_router(Arc::clone(&self.handler));
        let (tx, rx) = oneshot::channel::<()>();

        let mut guard = self.state.lock();
        guard.next_generation += 1;
        let generation = guard.next_generation;
        let weak_state = Arc::downgrade(&self.state);
        let task = tokio::spawn(async move {
            let res = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
            if let Some(state_arc) = weak_state.upgrade() {
                let mut st = state_arc.lock();
                if st
                    .server
                    .as_ref()
                    .is_some_and(|s| s.generation == generation)
                {
                    st.server = None;
                    if let Err(err) = res {
                        st.error = err.to_string();
                    }
                }
            }
        });
        guard.server = Some(RunningServer {
            generation,
            port: bound_port,
            shutdown_tx: Some(tx),
            task,
        });
        guard.error.clear();
    }

    /// Synchronize the listener state to match `enabled` and `port`.
    pub async fn sync(&self, enabled: bool, port: u16) {
        let _guard = self.sync_lock.lock().await;
        if !enabled || !valid_port(port) {
            self.stop_locked().await;
            self.state.lock().error.clear();
            return;
        }
        let already_bound = self
            .state
            .lock()
            .server
            .as_ref()
            .is_some_and(|s| s.port == port && !s.task.is_finished());
        if already_bound {
            return;
        }
        self.stop_locked().await;
        self.start_locked(port).await;
    }

    /// Return the current running status, bound port, and last startup/serve error.
    #[must_use]
    pub fn status(&self) -> SetupSiteStatus {
        let guard = self.state.lock();
        let active = guard.server.as_ref().filter(|s| !s.task.is_finished());
        SetupSiteStatus {
            running: active.is_some(),
            port: active.map(|s| s.port),
            error: guard.error.clone(),
        }
    }

    /// Stop the setup HTTP listener if currently running.
    pub async fn close(&self) {
        let _guard = self.sync_lock.lock().await;
        self.stop_locked().await;
    }
}
