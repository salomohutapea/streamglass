//! `/api/devices` routes against a synthetic driver.

use std::sync::Arc;

use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_api::{ApiConfig, ApiState, build_router};
use streamglass_core::EngineState;
use streamglass_platform::device_control::{
    ActionOutcome, Capability, DeviceAction, DeviceApp, DeviceDriver, DeviceHub, DeviceKind,
    DeviceState, DeviceSummary, MediaStore,
};
use streamglass_platform::{BoxFuture, PlatformError};
use streamglass_proxy::{ProxyConfig, ProxyRuntime};
use tokio::net::TcpListener;
use uuid::Uuid;

const UDID: &str = "6F9A1C2D-0000-4E8B-9A11-1234567890AB";
const TOKEN: &str = "synthetic-management-token-24chars";

#[derive(Default)]
struct FakeDriver {
    performed: Mutex<Vec<DeviceAction>>,
}

impl DeviceDriver for FakeDriver {
    fn kinds(&self) -> &'static [DeviceKind] {
        &[DeviceKind::IosSimulator]
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<DeviceSummary>, PlatformError>> {
        Box::pin(async {
            Ok(vec![DeviceSummary {
                id: DeviceKind::IosSimulator.device_id(UDID),
                kind: DeviceKind::IosSimulator,
                name: "iPhone 16".into(),
                os_version: Some("iOS 18.2".into()),
                model: None,
                state: DeviceState::Booted,
                capabilities: vec![Capability::Screenshot, Capability::OpenUrl],
                recording: false,
            }])
        })
    }

    fn apps<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<DeviceApp>, PlatformError>> {
        Box::pin(async {
            Ok(vec![DeviceApp {
                id: "app:ios-simulator:com.example.shop".into(),
                bundle_id: "com.example.shop".into(),
                name: "Shop".into(),
                version: None,
                user_installed: true,
                process_name: Some("Shop".into()),
            }])
        })
    }

    fn perform<'a>(
        &'a self,
        _: &'a str,
        action: &'a DeviceAction,
        _: &'a MediaStore,
    ) -> BoxFuture<'a, Result<ActionOutcome, PlatformError>> {
        Box::pin(async move {
            self.performed.lock().push(action.clone());
            Ok(ActionOutcome::message(action.label()))
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

struct Server {
    dir: std::path::PathBuf,
    port: u16,
    client: Client<hyper_util::client::legacy::connect::HttpConnector, Full<bytes::Bytes>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    async fn start(hub: Option<Arc<DeviceHub>>) -> Self {
        let dir = std::env::temp_dir().join(format!("streamglass-api-devices-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let engine = Arc::new(Mutex::new(EngineState::open(&dir, port, None).unwrap()));
        let proxy = ProxyRuntime::with_config(engine, ProxyConfig::new(&dir)).unwrap();
        let mut state = ApiState::new(proxy, ApiConfig::new(port, TOKEN));
        if let Some(hub) = hub {
            state = state.with_devices(hub);
        }
        let router = build_router(state);
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self {
            dir,
            port,
            client: Client::builder(TokioExecutor::new()).build_http(),
        }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let req = Request::builder()
            .method(method)
            .uri(format!("http://127.0.0.1:{}{path}", self.port))
            .header("Host", format!("127.0.0.1:{}", self.port))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .header("Content-Type", "application/json")
            .body(Full::new(bytes::Bytes::from(
                body.map(|b| b.to_string()).unwrap_or_default(),
            )))
            .unwrap();
        let resp = self.client.request(req).await.unwrap();
        let status = resp.status().as_u16();
        let raw = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&raw).unwrap_or(Value::Null))
    }
}

fn hub(driver: Arc<FakeDriver>) -> Arc<DeviceHub> {
    let media = std::env::temp_dir().join(format!("streamglass-api-media-{}", Uuid::new_v4()));
    Arc::new(DeviceHub::new(media).with_driver(driver))
}

#[tokio::test]
async fn device_routes_list_and_act_through_the_hub() {
    let driver = Arc::new(FakeDriver::default());
    let server = Server::start(Some(hub(driver.clone()))).await;
    let id = format!("ios-simulator:{UDID}");

    let (status, catalog) = server.call("GET", "/api/devices", None).await;
    assert_eq!(status, 200);
    assert_eq!(catalog["devices"][0]["id"], json!(id));
    assert_eq!(catalog["devices"][0]["osVersion"], json!("iOS 18.2"));
    assert_eq!(catalog["sources"][0]["available"], json!(true));

    let (status, apps) = server
        .call("GET", &format!("/api/devices/{id}/apps"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(apps[0]["bundleId"], json!("com.example.shop"));

    let (status, outcome) = server
        .call(
            "POST",
            &format!("/api/devices/{id}/actions"),
            Some(json!({"type": "openUrl", "url": "myapp://home"})),
        )
        .await;
    assert_eq!(status, 200, "{outcome}");
    assert_eq!(outcome["message"], json!("Open link"));
    assert_eq!(
        driver.performed.lock().as_slice(),
        &[DeviceAction::OpenUrl {
            url: "myapp://home".into()
        }]
    );

    let (status, media) = server
        .call("GET", &format!("/api/devices/{id}/media?limit=5"), None)
        .await;
    assert_eq!(status, 200);
    assert_eq!(media, json!([]));
}

#[tokio::test]
async fn device_routes_reject_unknown_or_unsafe_input() {
    let driver = Arc::new(FakeDriver::default());
    let server = Server::start(Some(hub(driver.clone()))).await;
    let id = format!("ios-simulator:{UDID}");
    let path = format!("/api/devices/{id}/actions");

    for body in [
        json!({"type": "runShell", "command": "ls"}),
        json!({"type": "openUrl", "url": "file:///etc/hosts"}),
        json!({"type": "clearAppData", "bundleId": "-rf"}),
    ] {
        let (status, _) = server.call("POST", &path, Some(body)).await;
        assert_eq!(status, 400);
    }
    let (status, _) = server
        .call(
            "POST",
            "/api/devices/android-device:x/actions",
            Some(json!({"type": "screenshot"})),
        )
        .await;
    assert_eq!(status, 409);
    assert!(driver.performed.lock().is_empty());
}

#[tokio::test]
async fn device_routes_answer_503_without_a_hub() {
    let server = Server::start(None).await;
    let (status, body) = server.call("GET", "/api/devices", None).await;
    assert_eq!(status, 503);
    assert_eq!(body["error"]["code"], json!("devices_unavailable"));
}

#[tokio::test]
async fn feature_routes_record_activity_and_need_a_provider() {
    let driver = Arc::new(FakeDriver::default());
    let server = Server::start(Some(hub(driver.clone()))).await;
    let id = format!("ios-simulator:{UDID}");

    let (status, _) = server
        .call(
            "POST",
            &format!("/api/devices/{id}/actions"),
            Some(json!({"type": "screenshot"})),
        )
        .await;
    assert_eq!(status, 200);
    let (status, activity) = server
        .call("GET", &format!("/api/devices/activity?device={id}"), None)
        .await;
    assert_eq!(status, 200, "{activity}");
    assert_eq!(activity[0]["deviceId"], json!(id));
    assert_eq!(activity[0]["ok"], json!(true));

    let (status, _) = server
        .call(
            "GET",
            &format!("/api/devices/{id}/apps/com.example.shop/files?path=../etc"),
            None,
        )
        .await;
    assert_eq!(status, 400);

    for path in [
        format!("/api/devices/{id}/logs?minLevel=warning"),
        format!("/api/devices/{id}/apps/com.example.shop/files?path=Library"),
        format!("/api/devices/{id}/apps/com.example.shop/file?path=Library/a.plist"),
        format!("/api/devices/{id}/views"),
        format!("/api/devices/{id}/frame"),
    ] {
        let (status, body) = server.call("GET", &path, None).await;
        assert_eq!(status, 409, "{path}: {body}");
        assert_eq!(body["error"]["code"], json!("unsupported"));
    }
}
