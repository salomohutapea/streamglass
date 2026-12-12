//! Device MCP tools against a synthetic driver and approval broker.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;
use serde_json::{Value, json};
use streamglass_core::EngineState;
use streamglass_mcp::approvals::ApprovalFuture;
use streamglass_mcp::device_tools::DEVICE_TOOL_COUNT;
use streamglass_mcp::{
    ApprovalBroker, ApprovalInput, ApprovalKind, McpContext, ToolCallExtra, ToolRegistry,
};
use streamglass_platform::device_control::{
    ActionOutcome, Capability, DeviceAction, DeviceApp, DeviceDriver, DeviceHub, DeviceKind,
    DeviceState, DeviceSummary, MediaStore,
};
use streamglass_platform::{BoxFuture, PlatformError};

const UDID: &str = "6F9A1C2D-0000-4E8B-9A11-1234567890AB";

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
                capabilities: vec![
                    Capability::Screenshot,
                    Capability::OpenUrl,
                    Capability::Push,
                    Capability::Appearance,
                    Capability::Permissions,
                    Capability::ClearData,
                    Capability::ListApps,
                    Capability::Location,
                    Capability::LocationRoute,
                    Capability::Accessibility,
                ],
                recording: false,
            }])
        })
    }

    fn apps<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<DeviceApp>, PlatformError>> {
        Box::pin(async { Ok(Vec::new()) })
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

struct Broker {
    allow: AtomicBool,
    prompts: Mutex<Vec<ApprovalInput>>,
}

impl ApprovalBroker for Broker {
    fn confirm(&self, request: ApprovalInput) -> ApprovalFuture<'_> {
        self.prompts.lock().push(request);
        let allow = self.allow.load(Ordering::SeqCst);
        Box::pin(async move { allow })
    }

    fn sign_approval(&self, _stamp: &str) -> Option<String> {
        None
    }
}

struct Harness {
    dir: std::path::PathBuf,
    reg: ToolRegistry,
    ctx: McpContext,
    driver: Arc<FakeDriver>,
    broker: Arc<Broker>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn harness(allow: bool) -> Harness {
    let dir = std::env::temp_dir().join(format!("sg-mcp-devices-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = Arc::new(Mutex::new(EngineState::open(&dir, 47822, None).unwrap()));
    let driver = Arc::new(FakeDriver::default());
    let broker = Arc::new(Broker {
        allow: AtomicBool::new(allow),
        prompts: Mutex::new(Vec::new()),
    });
    let hub = Arc::new(DeviceHub::new(dir.join("media")).with_driver(driver.clone()));
    let approvals: Arc<dyn ApprovalBroker> = broker.clone();
    let ctx = McpContext::new(state, None, None, approvals).with_devices(hub);
    Harness {
        reg: ToolRegistry::for_context(&ctx),
        dir,
        ctx,
        driver,
        broker,
    }
}

async fn call(h: &Harness, name: &str, args: Value) -> (bool, String) {
    let out = h
        .reg
        .call(&h.ctx, name, args, ToolCallExtra::default())
        .await
        .map_err(|e| e.to_string());
    match out {
        Ok(out) => (
            out.is_error != Some(true),
            out.content
                .first()
                .map(|c| c.text.clone())
                .unwrap_or_default(),
        ),
        Err(e) => (false, e),
    }
}

fn id() -> String {
    format!("ios-simulator:{UDID}")
}

#[test]
fn device_tools_only_register_with_a_hub() {
    assert_eq!(
        ToolRegistry::build_for(true, true).len(),
        ToolRegistry::build(true).len() + DEVICE_TOOL_COUNT
    );
    assert_eq!(
        ToolRegistry::build_for(false, false).len(),
        ToolRegistry::build(false).len()
    );
    let names: Vec<String> = ToolRegistry::build_for(false, true)
        .list()
        .into_iter()
        .map(|t| t.name)
        .collect();
    for name in [
        "list_devices",
        "list_device_apps",
        "take_screenshot",
        "open_deep_link",
        "send_push_notification",
        "set_appearance",
        "set_app_permission",
        "clear_app_data",
        "read_device_logs",
        "list_app_files",
        "read_app_file",
        "get_view_hierarchy",
        "list_device_activity",
        "set_device_location",
        "set_device_conditions",
    ] {
        assert!(names.iter().any(|n| n == name), "{name}");
    }
}

#[tokio::test]
async fn listing_and_appearance_need_no_approval() {
    let h = harness(false);
    let (ok, text) = call(&h, "list_devices", json!({})).await;
    assert!(ok, "{text}");
    let catalog: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(catalog["devices"][0]["id"], json!(id()));
    let (ok, text) = call(
        &h,
        "set_appearance",
        json!({"deviceId": id(), "appearance": "dark"}),
    )
    .await;
    assert!(ok, "{text}");
    assert!(h.broker.prompts.lock().is_empty());
}

#[tokio::test]
async fn reading_a_device_asks_once_and_then_stays_allowed() {
    let h = harness(true);
    for _ in 0..3 {
        let (ok, text) = call(&h, "take_screenshot", json!({"deviceId": id()})).await;
        assert!(ok, "{text}");
    }
    let prompts = h.broker.prompts.lock().clone();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].title.contains("iPhone 16"));
    assert!(prompts[0].detail.iter().any(|d| d.contains("logs")));
}

#[tokio::test]
async fn a_declined_read_reads_nothing_and_asks_again_next_time() {
    let h = harness(false);
    for _ in 0..2 {
        let (ok, _) = call(&h, "take_screenshot", json!({"deviceId": id()})).await;
        assert!(!ok);
    }
    assert!(h.driver.performed.lock().is_empty());
    assert_eq!(h.broker.prompts.lock().len(), 2);
}

#[tokio::test]
async fn every_read_tool_waits_for_the_device_grant() {
    for (tool, args) in [
        ("take_screenshot", json!({"deviceId": id()})),
        ("read_device_logs", json!({"deviceId": id()})),
        ("get_view_hierarchy", json!({"deviceId": id()})),
        (
            "list_app_files",
            json!({"deviceId": id(), "bundleId": "com.example.shop"}),
        ),
    ] {
        let h = harness(false);
        let (ok, _) = call(&h, tool, args).await;
        assert!(!ok, "{tool}");
        let prompts = h.broker.prompts.lock().clone();
        assert_eq!(prompts.len(), 1, "{tool}");
        assert!(prompts[0].title.starts_with("Let the agent read"), "{tool}");
    }
}

#[tokio::test]
async fn changing_tools_ask_first_and_stop_when_denied() {
    let h = harness(false);
    let (ok, _) = call(
        &h,
        "clear_app_data",
        json!({"deviceId": id(), "bundleId": "com.example.shop"}),
    )
    .await;
    assert!(!ok);
    assert!(h.driver.performed.lock().is_empty());
    let prompt = h.broker.prompts.lock()[0].clone();
    assert_eq!(prompt.kind, ApprovalKind::Device);
    assert!(prompt.title.contains("iPhone 16"));
    assert!(prompt.detail.iter().any(|d| d == "App: com.example.shop"));
}

#[tokio::test]
async fn approved_push_runs_and_invalid_input_never_prompts() {
    let h = harness(true);
    let (ok, text) = call(
        &h,
        "send_push_notification",
        json!({"deviceId": id(), "bundleId": "com.example.shop", "payload": {"aps": {"alert": "Hi"}}}),
    )
    .await;
    assert!(ok, "{text}");
    assert_eq!(h.broker.prompts.lock().len(), 1);
    assert!(
        h.broker.prompts.lock()[0]
            .source
            .as_deref()
            .is_some_and(|s| s.contains("\"alert\""))
    );

    for (tool, args) in [
        (
            "open_deep_link",
            json!({"deviceId": id(), "url": "file:///etc/hosts"}),
        ),
        (
            "send_push_notification",
            json!({"deviceId": id(), "bundleId": "com.example.shop", "payload": {"alert": 1}}),
        ),
        (
            "set_app_permission",
            json!({"deviceId": id(), "bundleId": "com.example.shop", "service": "camera", "change": "grant"}),
        ),
        ("take_screenshot", json!({"deviceId": "ios-simulator:nope"})),
        ("list_device_apps", json!({"deviceId": id(), "extra": 1})),
    ] {
        let (ok, text) = call(&h, tool, args).await;
        assert!(!ok, "{tool} accepted bad input: {text}");
    }
    assert_eq!(h.broker.prompts.lock().len(), 1);
    assert_eq!(h.driver.performed.lock().len(), 1);
}

#[tokio::test]
async fn simulation_tools_run_without_approval_and_are_recorded() {
    let h = harness(false);
    for args in [
        json!({"deviceId": id(), "mode": "set", "latitude": 52.37, "longitude": 4.89}),
        json!({"deviceId": id(), "mode": "route", "waypoints": [
            {"latitude": 52.37, "longitude": 4.89},
            {"latitude": 52.38, "longitude": 4.90}
        ], "speedKmh": 30}),
        json!({"deviceId": id(), "mode": "clear"}),
    ] {
        let (ok, text) = call(&h, "set_device_location", args).await;
        assert!(ok, "{text}");
    }
    let (ok, text) = call(
        &h,
        "set_device_conditions",
        json!({"deviceId": id(), "contentSize": "accessibility-large", "highContrast": true}),
    )
    .await;
    assert!(ok, "{text}");
    assert!(h.broker.prompts.lock().is_empty());
    assert_eq!(h.driver.performed.lock().len(), 5);

    let (ok, text) = call(
        &h,
        "list_device_activity",
        json!({"deviceId": id(), "limit": 2}),
    )
    .await;
    assert!(ok, "{text}");
    let entries: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(entries.as_array().map(Vec::len), Some(2));

    for args in [
        json!({"deviceId": id(), "mode": "set", "latitude": 95.0, "longitude": 4.89}),
        json!({"deviceId": id(), "mode": "route", "waypoints": [{"latitude": 1, "longitude": 1}]}),
        json!({"deviceId": id(), "mode": "teleport"}),
    ] {
        let (ok, _) = call(&h, "set_device_location", args).await;
        assert!(!ok);
    }
    let (ok, _) = call(&h, "set_device_conditions", json!({"deviceId": id()})).await;
    assert!(!ok);
    let (ok, _) = call(
        &h,
        "set_device_conditions",
        json!({"deviceId": id(), "airplaneMode": true}),
    )
    .await;
    assert!(!ok, "airplane mode is not a simulator capability");
    assert_eq!(h.driver.performed.lock().len(), 5);
}

#[tokio::test]
async fn reading_app_files_asks_first_and_features_need_a_provider() {
    let h = harness(false);
    let (ok, _) = call(
        &h,
        "read_app_file",
        json!({"deviceId": id(), "bundleId": "com.example.shop", "path": "Library/Preferences/shop.plist"}),
    )
    .await;
    assert!(!ok);
    let prompt = h.broker.prompts.lock()[0].clone();
    assert!(prompt.title.contains("shop.plist"));
    assert!(
        prompt
            .detail
            .iter()
            .any(|d| d == "File: Library/Preferences/shop.plist")
    );

    for (tool, args) in [
        (
            "read_app_file",
            json!({"deviceId": id(), "bundleId": "com.example.shop", "path": "../etc"}),
        ),
        (
            "read_app_file",
            json!({"deviceId": id(), "bundleId": "com.example.shop", "path": "/"}),
        ),
        (
            "list_app_files",
            json!({"deviceId": id(), "bundleId": "com.example.shop"}),
        ),
        (
            "read_device_logs",
            json!({"deviceId": id(), "minLevel": "loud"}),
        ),
        ("read_device_logs", json!({"deviceId": id()})),
        ("get_view_hierarchy", json!({"deviceId": id()})),
    ] {
        let (ok, text) = call(&h, tool, args).await;
        assert!(!ok, "{tool} should fail: {text}");
    }
    // The file read asks, and each valid read tool asks for its device grant first.
    assert_eq!(h.broker.prompts.lock().len(), 4);
}
