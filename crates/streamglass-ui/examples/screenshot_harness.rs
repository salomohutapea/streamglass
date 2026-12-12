//! Off-screen Metal screenshot harness for the Rust/GPUI Streamglass UI.
//!
//! Renders every window, overlay and notable state of the app into PNGs *without* showing
//! anything on screen: GPUI's `VisualTestAppContext` opens windows at `(-10000, -10000)` and
//! `Window::render_to_image` reads the real Metal-rendered scene back.
//!
//! ```text
//! cargo run -p streamglass-ui --example screenshot_harness \
//!     --features screenshot-harness -- <output_dir> [scene-name-filter...]
//! ```
//!
//! Hygiene (AGENTS.md):
//! - Every payload is synthetic (`MockBridge` + the fixtures below). No real capture, CA key,
//!   credential or application-data profile is read; the bridge `data_dir` is a private temp
//!   directory that is removed on exit.
//! - Windows are built directly (never through `window_manager::open_route`), so nothing can open
//!   on the user's display, and a running `Streamglass.app` is never touched.
//! - The only library changes the harness needs are four `#[cfg(feature = "screenshot-harness")]`
//!   accessors: `WorkbenchRoot::harness_sidebar`, `Sidebar::harness_open_editor`,
//!   `Sidebar::harness_toggle_expanded` and `RuleEditorWindow::harness_begin_edit`. Behavior is unchanged.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, IntoElement, Modifiers,
    ParentElement as _, Render, ScrollDelta, ScrollEvent, Styled as _, VisualTestAppContext,
    Window, WindowBounds, WindowOptions, div, point, px, size,
};
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use streamglass_core::{
    ApplicationInfo, BodySide, CaptureAnnotation, CaptureRecord, CaptureSessionMeta, CodecProfile,
    FolderMutation, GateResolution, HttpMessage, LanPendingRequest, PendingGate,
    ProductivityConfig, Rule, RuleFolder, RuleImportSummary, ScenarioConfig, SettingsUpdate,
    SseEvent, SseStatus, StateRow, TimingBreakdown, TlsFailureInfo, TrafficRulesConfig,
};
use streamglass_platform::device_control::{
    ActionOutcome, ActivityEntry, DeviceAction, DeviceApp, DeviceCatalog, DeviceMedia,
    FileContents, FileEntry, InputCommand, InputSupport, LogBatch, LogLevel, LogLine, LogQuery,
    ProfileSample, StoragePath, ViewTree,
};
use streamglass_platform::device_setup::DeviceInventory;
use streamglass_platform::tooling::{InstallOutcome, Tool, ToolReport};
use streamglass_platform::updater::UpdateInfo;
use streamglass_platform::workspaces::WorkspaceList;
use streamglass_ui::bridge::prelude::*;
use streamglass_ui::bridge::{
    AboutInfo, ApprovalDecision, ApprovalKind, ApprovalRequest, BridgeResult, EngineSnapshot,
    ExportKind, ExportPayload, McpStatus, RuleKind, SearchRequest, SearchResponse, SettingsSection,
    SettingsSnapshot, SetupPage, ToolId, UiBackendBridge, UiEventSink, synthetic_row,
};
use streamglass_ui::editors::{PausedWindow, RuleEditorMode, RuleEditorWindow};
use streamglass_ui::inspector::{DetachedInspectorWindow, InspectorPanel};
use streamglass_ui::overlays::OverlayHost;
use streamglass_ui::prefs::{ColumnId, DeviceIcon, DeviceLabel, InspectorPosition, UiPreferences};
use streamglass_ui::shell::ShellSection;
use streamglass_ui::state::{
    ActiveOverlay, AppStore, ExtraCondition, InspectorTab, Joiner, MatchMode, SearchScope,
};
use streamglass_ui::theme::{ThemeMode, WindowKind, apply_streamglass_theme};
use streamglass_ui::windows::{AboutWindow, ConnectDeviceWindow, SettingsWindow, ToolsWindow};
use streamglass_ui::workbench::sidebar::domain_node_id;
use streamglass_ui::workbench::{WorkbenchRoot, traffic_table};
use streamglass_ui::{MockBridge, MockDeviceFeatures, SharedBridge};

/// Fixed epoch (2026-01-01T00:00:00Z) so every run renders identical data.
const T0: f64 = 1_767_225_600.0;

// ===========================================================================================
// Synthetic bridge: MockBridge plus realistic read-only payloads for tools/devices/MCP/etc.
// ===========================================================================================

macro_rules! delegate {
    ($( fn $name:ident(&self $(, $arg:ident : $ty:ty)* ) -> $ret:ty; )*) => {
        $( fn $name(&self $(, $arg: $ty)*) -> $ret { self.inner.$name($($arg),*) } )*
    };
}

struct HarnessBridge {
    inner: MockBridge,
    data_dir: PathBuf,
    snapshot: Mutex<EngineSnapshot>,
    inventory: Mutex<DeviceInventory>,
    mcp: McpStatus,
    approvals: Mutex<Vec<ApprovalRequest>>,
    traffic_tools: TrafficRulesConfig,
    productivity: ProductivityConfig,
    codecs: Vec<CodecProfile>,
    sessions: Vec<CaptureSessionMeta>,
    workspaces: WorkspaceList,
    jobs: Value,
}

impl HarnessBridge {
    fn new(data_dir: PathBuf) -> Self {
        let populated = fixtures::populated_snapshot();
        let inner = MockBridge::new(data_dir.clone())
            .with_snapshot(populated.clone())
            .with_device_catalog(fixtures::device_catalog())
            .with_device_features(fixtures::device_features());
        for record in fixtures::details() {
            inner.insert_detail(record);
        }
        inner.insert_device_apps(fixtures::IOS_ID, fixtures::device_apps());
        Self {
            inner,
            data_dir,
            snapshot: Mutex::new(populated),
            inventory: Mutex::new(fixtures::inventory()),
            mcp: fixtures::mcp_status(),
            approvals: Mutex::new(Vec::new()),
            traffic_tools: fixtures::traffic_tools(),
            productivity: fixtures::productivity(),
            codecs: fixtures::codecs(),
            sessions: fixtures::sessions(),
            workspaces: fixtures::workspaces(),
            jobs: fixtures::repeat_jobs(),
        }
    }

    fn set_snapshot(&self, snapshot: EngineSnapshot) {
        *self.snapshot.lock() = snapshot;
    }
}

impl LifecycleBridge for HarnessBridge {
    fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }
    fn snapshot(&self) -> BridgeResult<EngineSnapshot> {
        Ok(self.snapshot.lock().clone())
    }
    delegate! {
        fn subscribe(&self, sink: UiEventSink) -> ();
        fn about_info(&self) -> BridgeResult<AboutInfo>;
        fn update_status(&self, force: bool) -> BridgeResult<Option<UpdateInfo>>;
    }
}

impl CaptureBridge for HarnessBridge {
    delegate! {
        fn toggle_capture(&self) -> BridgeResult<SettingsSnapshot>;
        fn toggle_proxy(&self) -> BridgeResult<SettingsSnapshot>;
        fn clear_captures(&self, device: Option<String>) -> BridgeResult<usize>;
        fn delete_records(&self, ids: Vec<String>) -> BridgeResult<usize>;
        fn pin_record(&self, id: String, pinned: bool) -> BridgeResult<()>;
        fn set_record_saved(&self, id: String, saved: bool) -> BridgeResult<()>;
        fn annotate_record(&self, id: String, annotation: CaptureAnnotation) -> BridgeResult<()>;
        fn get_record_detail(&self, id: String) -> BridgeResult<Option<CaptureRecord>>;
        fn get_record_analysis(&self, id: String) -> BridgeResult<Value>;
        fn load_full_body(&self, id: String, side: BodySide) -> BridgeResult<String>;
        fn load_full_body_raw(&self, id: String, side: BodySide) -> BridgeResult<Vec<u8>>;
        fn load_all_events(&self, id: String) -> BridgeResult<Vec<SseEvent>>;
        fn search(&self, request: SearchRequest) -> BridgeResult<SearchResponse>;
        fn device_names(&self, addresses: Vec<String>) -> BridgeResult<BTreeMap<String, String>>;
    }
}

impl SettingsBridge for HarnessBridge {
    delegate! {
        fn settings_update(&self, update: SettingsUpdate) -> BridgeResult<SettingsSnapshot>;
        fn settings_resolve_lan_device(&self, address: String, allow: bool) -> BridgeResult<()>;
        fn settings_forget_lan_device(&self, address: String) -> BridgeResult<()>;
    }
}

impl RulesBridge for HarnessBridge {
    delegate! {
        fn save_rules(&self, kind: RuleKind, rules: Vec<Rule>, expected_revision: u64) -> BridgeResult<u64>;
        fn rules_import(&self, bundles: Vec<Value>) -> BridgeResult<RuleImportSummary>;
        fn rules_create_folder(&self, input: FolderMutation) -> BridgeResult<RuleFolder>;
        fn rules_update_folder(&self, id: String, input: FolderMutation) -> BridgeResult<RuleFolder>;
        fn rules_delete_folder(&self, id: String) -> BridgeResult<()>;
    }
}

impl TrafficToolsBridge for HarnessBridge {
    fn get_traffic_tools(&self) -> BridgeResult<TrafficRulesConfig> {
        Ok(self.traffic_tools.clone())
    }
    fn get_productivity(&self) -> BridgeResult<ProductivityConfig> {
        Ok(self.productivity.clone())
    }
    fn get_codecs(&self) -> BridgeResult<Vec<CodecProfile>> {
        Ok(self.codecs.clone())
    }
    delegate! {
        fn save_traffic_tools(&self, config: TrafficRulesConfig, expected_revision: u64) -> BridgeResult<u64>;
        fn save_scenarios(&self, scenarios: Vec<ScenarioConfig>) -> BridgeResult<()>;
        fn save_codecs(&self, codecs: Vec<CodecProfile>) -> BridgeResult<()>;
        fn set_codec_key(&self, codec_id: String, key: String) -> BridgeResult<()>;
        fn save_productivity(&self, config: ProductivityConfig, expected_revision: u64) -> BridgeResult<u64>;
    }
}

impl GatesBridge for HarnessBridge {
    fn approvals(&self) -> BridgeResult<Vec<ApprovalRequest>> {
        Ok(self.approvals.lock().clone())
    }
    delegate! {
        fn resolve_gate(&self, token: String, resolution: GateResolution) -> BridgeResult<()>;
        fn approve_mcp(&self, id: String, decision: ApprovalDecision) -> BridgeResult<()>;
        fn approve_lan(&self, address: String, decision: ApprovalDecision) -> BridgeResult<()>;
    }
}

impl ReplayBridge for HarnessBridge {
    fn repeat_jobs(&self) -> BridgeResult<Value> {
        Ok(self.jobs.clone())
    }
    delegate! {
        fn replay(&self, request: Value) -> BridgeResult<String>;
        fn repeat_start(&self, config: Value) -> BridgeResult<String>;
        fn repeat_cancel(&self, job_id: String) -> BridgeResult<()>;
    }
}

impl SessionsBridge for HarnessBridge {
    fn sessions_list(&self) -> BridgeResult<Vec<CaptureSessionMeta>> {
        Ok(self.sessions.clone())
    }
    delegate! {
        fn sessions_save(&self, name: String) -> BridgeResult<CaptureSessionMeta>;
        fn sessions_get(&self, id: String) -> BridgeResult<Value>;
        fn sessions_delete(&self, id: String) -> BridgeResult<()>;
        fn sessions_import(&self, bytes: Vec<u8>) -> BridgeResult<CaptureSessionMeta>;
        fn sessions_export(&self, id: String) -> BridgeResult<ExportPayload>;
    }
}

impl WorkspacesBridge for HarnessBridge {
    fn workspaces_list(&self) -> BridgeResult<WorkspaceList> {
        Ok(self.workspaces.clone())
    }
    delegate! {
        fn workspaces_save(&self, id: Option<String>, name: String) -> BridgeResult<WorkspaceList>;
        fn workspaces_load(&self, id: String) -> BridgeResult<WorkspaceList>;
        fn workspaces_rename(&self, id: String, name: String) -> BridgeResult<WorkspaceList>;
        fn workspaces_delete(&self, id: String) -> BridgeResult<WorkspaceList>;
    }
}

impl DevicesSetupBridge for HarnessBridge {
    fn devices_inventory(&self) -> BridgeResult<DeviceInventory> {
        Ok(self.inventory.lock().clone())
    }
    delegate! {
        fn devices_watch(&self, enabled: bool) -> BridgeResult<()>;
        fn devices_list(&self, options: Value) -> BridgeResult<Value>;
        fn devices_connect(&self, input: Value) -> BridgeResult<Value>;
        fn devices_disconnect(&self, input: Value) -> BridgeResult<Value>;
        fn devices_revert_all(&self, input: Value) -> BridgeResult<Value>;
        fn devices_set_options(&self, patch: Value) -> BridgeResult<Value>;
        fn devices_action(&self, action: Value) -> BridgeResult<Value>;
        fn devices_confirm_user_cert(&self, input: Value) -> BridgeResult<Value>;
        fn devices_reopen_cert_installer(&self, input: Value) -> BridgeResult<Value>;
        fn devices_start_adb_pairing(&self, input: Value) -> BridgeResult<Value>;
        fn devices_cancel_adb_pairing(&self, input: Value) -> BridgeResult<Value>;
        fn devices_setup_site(&self, input: Value) -> BridgeResult<Value>;
        fn devices_reboot_simulator(&self, input: Value) -> BridgeResult<Value>;
    }
}

impl DeviceControlBridge for HarnessBridge {
    delegate! {
        fn device_catalog(&self) -> BridgeResult<DeviceCatalog>;
        fn device_apps(&self, device_id: String) -> BridgeResult<Vec<DeviceApp>>;
        fn device_perform(&self, device_id: String, action: DeviceAction) -> BridgeResult<ActionOutcome>;
        fn device_media(&self, device_id: Option<String>, limit: usize) -> BridgeResult<Vec<DeviceMedia>>;
        fn device_activity(&self, device_id: Option<String>, limit: usize) -> BridgeResult<Vec<ActivityEntry>>;
        fn device_logs(&self, device_id: String, query: LogQuery) -> BridgeResult<LogBatch>;
        fn device_files(&self, device_id: String, bundle_id: String, path: StoragePath) -> BridgeResult<Vec<FileEntry>>;
        fn device_read_file(&self, device_id: String, bundle_id: String, path: StoragePath) -> BridgeResult<FileContents>;
        fn device_view_tree(&self, device_id: String) -> BridgeResult<ViewTree>;
        fn device_frame(&self, device_id: String) -> BridgeResult<Vec<u8>>;
        fn device_input_support(&self, device_id: String) -> BridgeResult<InputSupport>;
        fn device_profile(&self, device_id: String, app_id: String) -> BridgeResult<ProfileSample>;
        fn tool_reports(&self) -> BridgeResult<Vec<ToolReport>>;
        fn install_tool(&self, tool: Tool) -> BridgeResult<InstallOutcome>;
        fn device_input(&self, device_id: String, command: InputCommand) -> BridgeResult<()>;
    }
}

impl AgentBridge for HarnessBridge {
    fn mcp_status(&self) -> BridgeResult<McpStatus> {
        Ok(self.mcp.clone())
    }
    fn mcp_copy_config(&self) -> BridgeResult<String> {
        Ok("{\"mcpServers\":{\"streamglass\":{\"url\":\"http://127.0.0.1:8900/mcp\"}}}".into())
    }
    delegate! {
        fn mcp_set_enabled(&self, enabled: bool) -> BridgeResult<McpStatus>;
        fn mcp_rotate_token(&self) -> BridgeResult<McpStatus>;
        fn mcp_forget_redirect(&self, target: String) -> BridgeResult<McpStatus>;
    }
}

impl ExportBridge for HarnessBridge {
    delegate! {
        fn export_record(&self, id: String, kind: ExportKind) -> BridgeResult<ExportPayload>;
        fn export_all(&self) -> BridgeResult<ExportPayload>;
        fn export_bundle(&self, ids: Vec<String>, kind: Option<ExportKind>) -> BridgeResult<ExportPayload>;
        fn curl_command(&self, id: String) -> BridgeResult<String>;
    }
}

// ===========================================================================================
// Synthetic fixtures (deterministic; nothing here is a real capture)
// ===========================================================================================

mod fixtures {
    use super::*;

    pub const REC_BOOKING: &str = "rec-0001";
    pub const REC_SEARCH: &str = "rec-0002";
    pub const REC_FORM: &str = "rec-0003";
    pub const REC_SSE: &str = "rec-0004";
    pub const REC_TLS: &str = "rec-0005";
    pub const IOS_ID: &str = "ios-simulator:6F3A9B2C-1D4E-4A5B-8C7D-9E0F1A2B3C4D";
    pub const ANDROID_ID: &str = "android-emulator:emulator-5554";

    #[derive(Clone, Copy)]
    struct Dev {
        device: &'static str,
        id: Option<&'static str>,
        name: Option<&'static str>,
        platform: Option<&'static str>,
    }
    const MAC: Dev = Dev {
        device: "127.0.0.1",
        id: None,
        name: None,
        platform: Some("mac"),
    };
    const IOS: Dev = Dev {
        device: "127.0.0.1",
        id: Some(IOS_ID),
        name: Some("iPhone 16 Pro"),
        platform: Some("ios"),
    };
    const ANDROID: Dev = Dev {
        device: "127.0.0.1",
        id: Some(ANDROID_ID),
        name: Some("Pixel 8 API 35"),
        platform: Some("android"),
    };
    const LAN: Dev = Dev {
        device: "192.168.1.42",
        id: None,
        name: None,
        platform: None,
    };

    fn app(name: &str, bundle: &str) -> ApplicationInfo {
        ApplicationInfo {
            id: Some(bundle.to_string()),
            name: Some(name.to_string()),
            kind: Some("application".into()),
            pid: Some(4200),
            bundle_id: Some(bundle.to_string()),
            platform: Some("mac".into()),
            icon: None,
            extra: Map::new(),
        }
    }

    fn host_port(url: &str) -> (String, u16) {
        let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
        let authority = rest.split(['/', '?']).next().unwrap_or("");
        let default = if scheme == "http" { 80 } else { 443 };
        match authority.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => {
                (h.to_string(), p.parse().unwrap_or(default))
            }
            _ => (authority.to_string(), default),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn row(
        n: usize,
        method: &str,
        url: &str,
        status: Option<u16>,
        dev: Dev,
        application: Option<ApplicationInfo>,
        content_type: &str,
        duration: f64,
    ) -> StateRow {
        let mut r = synthetic_row(
            &format!("rec-{n:04}"),
            method,
            url,
            T0 + 3600.0 + n as f64 * 7.37,
        );
        let (host, port) = host_port(url);
        r.seq = Some(n as u64);
        r.status_code = status;
        r.device = dev.device.to_string();
        r.device_id = dev.id.map(String::from);
        r.device_name = dev.name.map(String::from);
        r.device_platform = dev.platform.map(String::from);
        r.client_is_local = Some(dev.device == "127.0.0.1");
        r.host = Some(host);
        r.port = Some(port);
        r.application = application;
        r.response_content_type = content_type.to_string();
        r.request_content_type = if method == "POST" {
            "application/json".into()
        } else {
            String::new()
        };
        r.duration_ms = Some(duration);
        r.ended_at = Some(r.started_at + duration / 1000.0);
        r.server_ms = Some((duration * 0.62).round());
        if url.starts_with("https") {
            r.is_encrypted = Some(true);
            r.ssl_inspected = Some(true);
        }
        r
    }

    pub fn rows() -> Vec<StateRow> {
        let safari = || Some(app("Safari", "com.apple.Safari"));
        let chrome = || Some(app("Google Chrome", "com.google.Chrome"));
        let slack = || Some(app("Slack", "com.tinyspeck.slackmacgap"));
        let mut rows = vec![
            row(
                1,
                "POST",
                "https://api.travelmate.test/v2/bookings",
                Some(201),
                MAC,
                safari(),
                "application/json",
                184.0,
            ),
            row(
                2,
                "GET",
                "https://api.travelmate.test/v2/flights/search?from=CGK&to=DPS&adults=2",
                Some(200),
                MAC,
                safari(),
                "application/json",
                412.0,
            ),
            row(
                3,
                "POST",
                "https://auth.travelmate.test/oauth/token",
                Some(200),
                MAC,
                chrome(),
                "application/json",
                96.0,
            ),
            row(
                4,
                "GET",
                "https://events.travelmate.test/v1/stream/prices",
                Some(200),
                MAC,
                chrome(),
                "text/event-stream",
                5200.0,
            ),
            row(
                5,
                "CONNECT",
                "https://pay.travelmate.test:443",
                None,
                MAC,
                slack(),
                "",
                41.0,
            ),
            row(
                6,
                "GET",
                "https://images.example.test/hero/bali-1600.webp",
                Some(200),
                IOS,
                None,
                "image/webp",
                233.0,
            ),
            row(
                7,
                "GET",
                "https://cdn.travelmate.test/static/app.3f9a1c.js",
                Some(304),
                ANDROID,
                None,
                "application/javascript",
                58.0,
            ),
            row(
                8,
                "GET",
                "https://api.travelmate.test/v2/me",
                Some(401),
                IOS,
                None,
                "application/json",
                77.0,
            ),
            row(
                9,
                "GET",
                "http://telemetry.example.test/collect?e=app_open&v=7.4.1",
                Some(204),
                LAN,
                None,
                "",
                22.0,
            ),
            row(
                10,
                "POST",
                "https://api.travelmate.test/v2/cart",
                Some(500),
                ANDROID,
                None,
                "application/json",
                1304.0,
            ),
            row(
                11,
                "GET",
                "https://api.travelmate.test/v2/destinations?region=id",
                Some(200),
                MAC,
                safari(),
                "application/json",
                143.0,
            ),
            row(
                12,
                "GET",
                "https://api.travelmate.test/v2/destinations/dps/hotels",
                Some(200),
                MAC,
                safari(),
                "application/json",
                301.0,
            ),
            row(
                13,
                "GET",
                "https://cdn.travelmate.test/static/app.css",
                Some(200),
                MAC,
                safari(),
                "text/css",
                31.0,
            ),
            row(
                14,
                "GET",
                "https://cdn.travelmate.test/static/logo.svg",
                Some(200),
                MAC,
                safari(),
                "image/svg+xml",
                19.0,
            ),
            row(
                15,
                "PUT",
                "https://api.travelmate.test/v2/me/preferences",
                Some(204),
                IOS,
                None,
                "",
                88.0,
            ),
            row(
                16,
                "GET",
                "https://api.travelmate.test/v2/promotions",
                Some(404),
                ANDROID,
                None,
                "application/json",
                64.0,
            ),
            row(
                17,
                "GET",
                "https://images.example.test/hero/lombok-800.jpg",
                Some(200),
                MAC,
                chrome(),
                "image/jpeg",
                187.0,
            ),
            row(
                18,
                "DELETE",
                "https://api.travelmate.test/v2/cart/items/9921",
                Some(200),
                IOS,
                None,
                "application/json",
                102.0,
            ),
            row(
                19,
                "GET",
                "https://auth.travelmate.test/.well-known/jwks.json",
                Some(200),
                MAC,
                chrome(),
                "application/json",
                44.0,
            ),
            row(
                20,
                "POST",
                "http://telemetry.example.test/events",
                Some(202),
                LAN,
                None,
                "application/json",
                36.0,
            ),
            row(
                21,
                "GET",
                "https://api.travelmate.test/v2/flights/CGK-DPS/fares",
                Some(301),
                MAC,
                safari(),
                "text/html",
                52.0,
            ),
            row(
                22,
                "GET",
                "https://api.travelmate.test/v2/bookings/BK-20481",
                Some(200),
                MAC,
                safari(),
                "application/json",
                129.0,
            ),
            row(
                23,
                "PATCH",
                "https://api.travelmate.test/v2/bookings/BK-20481",
                Some(200),
                MAC,
                safari(),
                "application/json",
                211.0,
            ),
            row(
                24,
                "GET",
                "https://api.travelmate.test/v2/notifications",
                None,
                IOS,
                None,
                "application/json",
                0.0,
            ),
        ];
        // rec-0004: live SSE stream.
        {
            let r = &mut rows[3];
            r.is_sse = true;
            r.event_count = 12;
            r.sse_status = Some(SseStatus::Streaming);
            r.has_json_events = true;
            r.state = "streaming".into();
            r.ended_at = None;
        }
        // rec-0005: TLS-failed tunnel.
        {
            let r = &mut rows[4];
            r.kind = "tunnel".into();
            r.state = "error".into();
            r.ssl_inspected = Some(false);
            r.error = Some("TLS handshake failed".into());
            r.tls_failure = Some(tls_failure());
            r.response_content_type = String::new();
        }
        // rec-0010: server error. rec-0024: in-flight request.
        rows[9].state = "complete".into();
        rows[23].state = "pending".into();
        rows[23].ended_at = None;
        rows[23].duration_ms = None;
        rows[23].server_ms = None;
        // Pins, a highlight note and an assertion summary.
        rows[0].pinned = true;
        rows[21].pinned = true;
        rows[1].annotation = Some(CaptureAnnotation {
            note: "Search latency regression".into(),
            color: "amber".into(),
        });
        rows[2].annotation = Some(CaptureAnnotation {
            note: String::new(),
            color: "blue".into(),
        });
        // Engine order is newest first.
        rows.reverse();
        rows
    }

    fn tls_failure() -> TlsFailureInfo {
        TlsFailureInfo {
            side: "client".into(),
            reason: "certificate unknown (client does not trust the Streamglass CA)".into(),
            at: T0 + 3600.0 + 5.0 * 7.37,
            likely_cause:
                "The app or device has not installed and trusted the Streamglass certificate."
                    .into(),
        }
    }

    pub fn settings() -> SettingsSnapshot {
        let mut s = SettingsSnapshot {
            proxy_running: true,
            ..Default::default()
        };
        s.settings.proxy_port = 8899;
        s.settings.tls_domains = vec!["api.travelmate.test".into(), "auth.travelmate.test".into()];
        s.settings.lan_devices = vec!["192.168.1.42".into()];
        s.settings.lan_allowed_destinations = vec!["*.travelmate.test".into()];
        s
    }

    pub fn rules() -> (Vec<Rule>, Vec<RuleFolder>) {
        fn rule(
            id: &str,
            name: &str,
            pattern: &str,
            method: &str,
            stages: &[&str],
            script: Option<&str>,
            order: f64,
            folder: Option<&str>,
            enabled: bool,
        ) -> Rule {
            let mut extra = Map::new();
            extra.insert("name".into(), json!(name));
            Rule {
                id: id.into(),
                pattern: pattern.into(),
                method: method.into(),
                stages: stages.iter().map(|s| s.to_string()).collect(),
                script: script.map(String::from),
                breakpoint: Some(script.is_none()),
                enabled: Some(enabled),
                order: Some(order),
                folder_id: folder.map(String::from),
                extra,
            }
        }
        let rules = vec![
            rule(
                "bp-1",
                "Booking submit",
                "https://api.travelmate.test/v2/bookings*",
                "POST",
                &["request"],
                None,
                1.0,
                Some("fld-bp"),
                true,
            ),
            rule(
                "bp-2",
                "Search responses",
                "https://api.travelmate.test/v2/flights/search*",
                "GET",
                &["response"],
                None,
                2.0,
                Some("fld-bp"),
                true,
            ),
            rule(
                "bp-3",
                "Auth token",
                "https://auth.travelmate.test/oauth/*",
                "*",
                &["request", "response"],
                None,
                3.0,
                None,
                false,
            ),
            rule(
                "js-1",
                "Stamp trace header",
                "https://api.travelmate.test/*",
                "*",
                &["request"],
                Some(
                    "export function onRequest(ctx) {\n  ctx.request.headers.set('x-trace-id', 'demo-' + ctx.id);\n  return ctx.request;\n}\n",
                ),
                1.0,
                Some("fld-js"),
                true,
            ),
            rule(
                "js-2",
                "Mask card numbers",
                "https://pay.travelmate.test/*",
                "POST",
                &["response"],
                Some(
                    "export function onResponse(ctx) {\n  const body = JSON.parse(ctx.response.body);\n  body.card = '**** **** **** ' + String(body.card).slice(-4);\n  ctx.response.body = JSON.stringify(body);\n  return ctx.response;\n}\n",
                ),
                2.0,
                None,
                true,
            ),
        ];
        let folders = vec![
            RuleFolder {
                id: "fld-bp".into(),
                name: "Bookings".into(),
                kind: "breakpoints".into(),
                parent_id: None,
                enabled: Some(true),
                expanded: Some(true),
                order: Some(1.0),
            },
            RuleFolder {
                id: "fld-js".into(),
                name: "Tracing".into(),
                kind: "scripts".into(),
                parent_id: None,
                enabled: Some(true),
                expanded: Some(true),
                order: Some(1.0),
            },
        ];
        (rules, folders)
    }

    pub fn pending_gates() -> Vec<PendingGate> {
        vec![
            PendingGate {
                token: "gate-aaaa".into(),
                record_id: REC_BOOKING.into(),
                stage: "request".into(),
                value: json!({
                    "url": "https://api.travelmate.test/v2/bookings",
                    "method": "POST",
                    "headers": [["Content-Type", "application/json"], ["Authorization", "Bearer demo-token"]],
                    "body": "{\n  \"flightId\": \"GA-402\",\n  \"passengers\": 2\n}"
                }),
                url: Some("https://api.travelmate.test/v2/bookings".into()),
                method: Some("POST".into()),
                matched_rules: vec!["bp-1".into()],
                paused_at: Some(now_ms() - 125_000),
            },
            PendingGate {
                token: "gate-bbbb".into(),
                record_id: REC_SEARCH.into(),
                stage: "response".into(),
                value: json!({
                    "statusCode": 200,
                    "headers": [["Content-Type", "application/json"]],
                    "body": "{\"results\":[{\"id\":\"GA-402\",\"price\":1250000}]}"
                }),
                url: Some("https://api.travelmate.test/v2/flights/search".into()),
                method: Some("GET".into()),
                matched_rules: vec!["bp-2".into()],
                paused_at: Some(now_ms() - 42_000),
            },
        ]
    }

    pub fn populated_snapshot() -> EngineSnapshot {
        let (rules, folders) = rules();
        let tools = traffic_tools();
        EngineSnapshot {
            revision: 42,
            instance: "harness".into(),
            settings: std::sync::Arc::new(settings()),
            records: streamglass_ui::shared_rows(rows()),
            lan_device_ttl_seconds: 3600,
            lan_addresses: vec!["192.168.1.20".into()],
            rules: std::sync::Arc::new(rules),
            rules_revision: 3,
            folders: std::sync::Arc::new(folders),
            traffic_tools: std::sync::Arc::new(tools.summary()),
            traffic_tools_revision: 2,
            productivity: streamglass_ui::bridge::ProductivitySummary {
                revision: 4,
                fields: 2,
                assertions: 2,
                replay_running: false,
            },
            saved_filters: std::sync::Arc::new(productivity().views),
            scenarios: std::sync::Arc::new(scenarios()),
            ..Default::default()
        }
    }

    pub fn empty_snapshot() -> EngineSnapshot {
        EngineSnapshot {
            revision: 1,
            instance: "harness".into(),
            settings: std::sync::Arc::new(SettingsSnapshot {
                proxy_running: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn b64(input: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let n = (u32::from(chunk[0]) << 16)
                | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
                | u32::from(*chunk.get(2).unwrap_or(&0));
            out.push(T[(n >> 18) as usize & 63] as char);
            out.push(T[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                T[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                T[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }

    pub fn traffic_tools() -> TrafficRulesConfig {
        serde_json::from_value(json!({
            "mapLocalRules": [
                {"id": "ml-1", "name": "Mock search results", "enabled": true, "method": "GET",
                 "pattern": "https://api.travelmate.test/v2/flights/search*", "statusCode": 200,
                 "headers": [["Content-Type", "application/json"]],
                 "bodyBase64": b64(b"{\"results\":[],\"mock\":true}"), "fileName": "empty-search.json"},
                {"id": "ml-2", "name": "Offline banner", "enabled": false, "method": "*",
                 "pattern": "https://cdn.travelmate.test/banner.json", "statusCode": 503,
                 "headers": [], "bodyBase64": b64(b"{}")}
            ],
            "mapRemoteRules": [
                {"id": "mr-1", "name": "Staging API", "enabled": true, "method": "*",
                 "pattern": "https://api.travelmate.test/*", "group": "Environments", "scheme": "https",
                 "host": "api.staging.travelmate.test", "keepHost": false,
                 "headerOps": [{"op": "set", "name": "x-env", "value": "staging"}]},
                {"id": "mr-2", "name": "Local dev", "enabled": false, "method": "GET",
                 "pattern": "https://images.example.test/*", "group": "Environments", "scheme": "http",
                 "host": "localhost", "port": 3000}
            ],
            "rewriteRules": [
                {"id": "rw-1", "name": "Strip tracking header", "enabled": true, "method": "*",
                 "pattern": "https://api.travelmate.test/*", "phase": "request",
                 "headerOps": [{"op": "remove", "name": "x-tracking-id"}]},
                {"id": "rw-2", "name": "Rename currency", "enabled": true, "method": "GET",
                 "pattern": "https://api.travelmate.test/v2/flights/*", "phase": "response",
                 "bodyFind": "\"IDR\"", "bodyReplace": "\"USD\""}
            ],
            "blockRules": [
                {"id": "bl-1", "name": "Block analytics", "enabled": true, "method": "*",
                 "pattern": "http://telemetry.example.test/*", "action": "status", "statusCode": 403,
                 "body": "Blocked by Streamglass"},
                {"id": "bl-2", "name": "Drop ads", "enabled": false, "method": "GET",
                 "pattern": "https://ads.example.test/*", "action": "drop", "statusCode": 0}
            ],
            "network": {"enabled": true, "delayMs": 250, "downloadKbps": 1500, "uploadKbps": 750,
                        "hostPattern": "*.travelmate.test", "deviceId": ""}
        }))
        .expect("traffic tools fixture")
    }

    pub fn scenarios() -> Vec<ScenarioConfig> {
        serde_json::from_value(json!([
            {"id": "sc-1", "name": "Slow prices stream", "pattern": "https://events.travelmate.test/*", "method": "GET",
             "enabled": true, "action": "delay", "eventCount": 3, "delayMs": 2000, "statusCode": 503},
            {"id": "sc-2", "name": "Drop mid-stream", "pattern": "https://events.travelmate.test/v1/stream/*", "method": "GET",
             "enabled": false, "action": "drop", "eventCount": 5, "delayMs": 1000, "statusCode": 503}
        ]))
        .expect("scenario fixture")
    }

    pub fn productivity() -> ProductivityConfig {
        serde_json::from_value(json!({
            "journey": {"paths": ["$.context.searchId", "$.searchId"], "headers": ["x-request-id"], "inventoryPath": "$.data.inventory"},
            "fields": [
                {"id": "cf-1", "name": "Booking ref", "locations": [
                    {"pattern": "https://api.travelmate.test/v2/bookings*", "method": "*", "source": "response", "path": "$.bookingRef"}]},
                {"id": "cf-2", "name": "Search ID", "locations": [
                    {"pattern": "https://api.travelmate.test/v2/flights/search*", "method": "GET", "source": "response", "path": "$.context.searchId"}]}
            ],
            "assertions": [
                {"id": "as-1", "name": "Booking has reference", "enabled": true, "pattern": "https://api.travelmate.test/v2/bookings*",
                 "method": "POST", "kind": "required-field", "path": "$.bookingRef", "source": "response", "eventName": "", "timeoutMs": 5000},
                {"id": "as-2", "name": "Price stream emits first data", "enabled": true, "pattern": "https://events.travelmate.test/*",
                 "method": "GET", "kind": "first-data", "path": "", "source": "event", "eventName": "price", "timeoutMs": 3000}
            ],
            "views": [
                {"id": "sv-1", "name": "Failing API calls", "filter": "travelmate", "scope": "url", "mode": "contains",
                 "protocols": ["https"], "statuses": [4, 5], "device": "", "application": null, "library": "all"},
                {"id": "sv-2", "name": "Streams", "filter": "", "scope": "url", "mode": "contains",
                 "protocols": [], "statuses": [], "device": "", "application": null, "library": "sse"}
            ]
        }))
        .expect("productivity fixture")
    }

    pub fn codecs() -> Vec<CodecProfile> {
        serde_json::from_value(json!([
            {"id": "cd-1", "name": "Base64 payload", "enabled": true, "pattern": "https://api.travelmate.test/v2/legacy/*",
             "kind": "base64", "compression": "none", "keyFormat": "base64", "allowEditing": true},
            {"id": "cd-2", "name": "Encrypted telemetry (AES-CBC)", "enabled": false, "pattern": "http://telemetry.example.test/*",
             "kind": "aes-cbc", "compression": "gzip", "keyFormat": "base64", "allowEditing": false}
        ]))
        .expect("codec fixture")
    }

    pub fn sessions() -> Vec<CaptureSessionMeta> {
        vec![
            CaptureSessionMeta {
                id: "ses-1".into(),
                name: "Checkout flow, happy path".into(),
                created_at: T0 + 1800.0,
                record_count: 48,
                bytes: 182_304,
            },
            CaptureSessionMeta {
                id: "ses-2".into(),
                name: "Search regression".into(),
                created_at: T0 + 7200.0,
                record_count: 112,
                bytes: 904_112,
            },
        ]
    }

    pub fn workspaces() -> WorkspaceList {
        serde_json::from_value(json!({
            "activeId": "ws-1",
            "workspaces": [
                {"id": "ws-1", "name": "Travelmate staging", "updatedAt": "2026-01-01T09:30:00.000Z"},
                {"id": "ws-2", "name": "Payments debugging", "updatedAt": "2026-01-01T11:05:00.000Z"}
            ]
        }))
        .expect("workspace fixture")
    }

    pub fn repeat_jobs() -> Value {
        json!({"jobs": [
            {"id": "job-1", "method": "GET", "url": "https://api.travelmate.test/v2/destinations", "state": "running", "count": 20,
             "results": (0..8).map(|_| json!({"statusCode": 200})).collect::<Vec<_>>()},
            {"id": "job-2", "method": "POST", "url": "https://api.travelmate.test/v2/cart", "state": "done", "count": 5,
             "results": [{"statusCode": 200}, {"statusCode": 200}, {"statusCode": 500}, {"statusCode": 200}, {"statusCode": 200}]}
        ]})
    }

    pub fn mcp_status() -> McpStatus {
        McpStatus {
            enabled: true,
            running: true,
            url: "http://127.0.0.1:8900/mcp".into(),
            token_masked: "sgmcp_••••••••3f9a".into(),
            warning: None,
            redirect_approvals: vec!["https://api.staging.travelmate.test".into()],
        }
    }

    pub fn approval() -> ApprovalRequest {
        ApprovalRequest {
            id: "apr-1".into(),
            kind: ApprovalKind::Redirect,
            title: "An AI agent wants to redirect traffic".into(),
            details: vec![
                ("Pattern".into(), "https://api.travelmate.test/*".into()),
                (
                    "Target".into(),
                    "https://api.staging.travelmate.test".into(),
                ),
                (
                    "Rule".into(),
                    "{\n  \"scheme\": \"https\",\n  \"host\": \"api.staging.travelmate.test\"\n}"
                        .into(),
                ),
            ],
            source: Some("Claude Code".into()),
            expires_at_ms: now_ms() + 29_500,
        }
    }

    pub fn lan_request() -> LanPendingRequest {
        LanPendingRequest {
            address: "192.168.1.77".into(),
            first_seen: T0 + 3600.0,
            last_seen: T0 + 3640.0,
            attempts: 4,
            denied: false,
        }
    }

    pub fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or_default()
    }

    /// A booted and a shut-down iOS simulator with every quick action available.
    pub fn device_catalog() -> DeviceCatalog {
        let caps = json!([
            "power",
            "screenshot",
            "recording",
            "openUrl",
            "push",
            "appearance",
            "permissions",
            "clearData",
            "appLifecycle",
            "listApps",
            "location",
            "accessibility",
            "logs",
            "storage",
            "viewTree",
            "mirror",
            "input",
            "profiler"
        ]);
        let android_caps = json!([
            "power",
            "screenshot",
            "recording",
            "openUrl",
            "push",
            "appearance",
            "permissions",
            "clearData",
            "appLifecycle",
            "listApps",
            "location",
            "locationRoute",
            "accessibility",
            "airplaneMode",
            "emulatorNetwork",
            "logs",
            "storage",
            "viewTree",
            "mirror",
            "input",
            "profiler"
        ]);
        serde_json::from_value(json!({
            "devices": [
                {
                    "id": IOS_ID,
                    "kind": "iosSimulator",
                    "name": "iPhone 16 Pro",
                    "osVersion": "iOS 18.2",
                    "model": "iPhone17,1",
                    "state": "booted",
                    "capabilities": caps,
                    "recording": false
                },
                {
                    "id": "ios-simulator:0A1B2C3D-4E5F-4061-8273-94A5B6C7D8E9",
                    "kind": "iosSimulator",
                    "name": "iPad Air 11-inch (M2)",
                    "osVersion": "iOS 18.2",
                    "model": "iPad14,8",
                    "state": "shutdown",
                    "capabilities": caps,
                    "recording": false
                },
                {
                    "id": ANDROID_ID,
                    "kind": "androidEmulator",
                    "name": "Pixel 9 emulator",
                    "osVersion": "Android 15",
                    "model": "sdk_gphone64_arm64",
                    "state": "booted",
                    "capabilities": android_caps,
                    "recording": false
                }
            ],
            "sources": [{ "kind": "iosSimulator", "available": true, "error": null }]
        }))
        .expect("device catalog fixture")
    }

    /// A synthetic phone screen drawn with flat colour blocks; nothing here is a real capture.
    fn phone_frame() -> PathBuf {
        let path = std::env::temp_dir().join("streamglass-harness-phone-frame.png");
        let mut image = image::RgbaImage::from_pixel(402, 874, image::Rgba([244, 246, 250, 255]));
        let mut block = |x: u32, y: u32, w: u32, h: u32, color: [u8; 4]| {
            for py in y..(y + h).min(874) {
                for px in x..(x + w).min(402) {
                    image.put_pixel(px, py, image::Rgba(color));
                }
            }
        };
        block(0, 0, 402, 96, [52, 120, 246, 255]);
        block(24, 120, 260, 34, [225, 230, 240, 255]);
        block(24, 180, 354, 180, [208, 216, 232, 255]);
        block(24, 380, 354, 96, [225, 230, 240, 255]);
        block(24, 640, 354, 52, [52, 120, 246, 255]);
        image.save(&path).expect("write synthetic frame");
        path
    }

    pub fn device_features() -> MockDeviceFeatures {
        let line = |seq: u64, level: LogLevel, tag: &str, message: &str| LogLine {
            seq,
            time: format!("09:41:{:02}.{:03}", seq * 3 % 60, seq * 37 % 1000),
            level,
            process: "TravelDemo".into(),
            pid: Some(4127),
            tag: tag.into(),
            message: message.into(),
        };
        let logs = vec![
            line(
                1,
                LogLevel::Info,
                "com.example.travel:app",
                "Launched with 3 saved trips",
            ),
            line(
                2,
                LogLevel::Debug,
                "com.example.travel:net",
                "GET /v2/me finished in 182 ms",
            ),
            line(
                3,
                LogLevel::Info,
                "com.example.travel:search",
                "Searching Jakarta to Bali, 2 adults",
            ),
            line(
                4,
                LogLevel::Warning,
                "com.example.travel:net",
                "Slow response from api.travelmate.test (2.4 s)",
            ),
            line(
                5,
                LogLevel::Debug,
                "com.example.travel:cache",
                "Loaded 24 fares from the cache",
            ),
            line(
                6,
                LogLevel::Error,
                "com.example.travel:pay",
                "Payment sheet could not open: no saved card",
            ),
            line(
                7,
                LogLevel::Info,
                "com.example.travel:app",
                "Moved to the background",
            ),
        ];
        let entry = |name: &str, path: &str, is_dir: bool, size: Option<u64>| FileEntry {
            name: name.into(),
            path: StoragePath::parse(path).expect("fixture path"),
            is_dir,
            size,
            modified: Some("2026-01-01 09:41".into()),
        };
        let mut files = std::collections::HashMap::new();
        files.insert(
            String::new(),
            vec![
                entry("Documents", "Documents", true, None),
                entry("Library", "Library", true, None),
                entry("tmp", "tmp", true, None),
            ],
        );
        files.insert(
            "Documents".into(),
            vec![
                entry("trips.json", "Documents/trips.json", false, Some(4_812)),
                entry("profile.plist", "Documents/profile.plist", false, Some(932)),
                entry(
                    "receipt-0412.pdf",
                    "Documents/receipt-0412.pdf",
                    false,
                    Some(128_400),
                ),
            ],
        );
        let view_tree = serde_json::from_value(json!({
            "root": {
                "role": "Window", "label": null, "value": null, "identifier": null,
                "frame": {"x": 0.0, "y": 0.0, "width": 402.0, "height": 874.0},
                "interactive": false,
                "children": [
                    {"role": "Button", "label": "Search flights", "value": null, "identifier": "search",
                     "frame": {"x": 24.0, "y": 640.0, "width": 354.0, "height": 52.0},
                     "interactive": true, "children": []},
                    {"role": "Button", "label": null, "value": null, "identifier": "close",
                     "frame": {"x": 350.0, "y": 70.0, "width": 28.0, "height": 28.0},
                     "interactive": true, "children": []},
                    {"role": "StaticText", "label": "Where to next?", "value": null, "identifier": null,
                     "frame": {"x": 24.0, "y": 120.0, "width": 260.0, "height": 34.0},
                     "interactive": false, "children": []}
                ]
            },
            "pointsPerUnit": 1.0, "minTarget": 44.0, "truncated": false,
            "issues": [
                {"kind": "missingLabel", "path": [1], "role": "Button", "detail": "This button has no label for screen readers."},
                {"kind": "smallTarget", "path": [1], "role": "Button", "detail": "28 by 28 points; aim for at least 44."}
            ],
            "note": null
        }))
        .expect("view tree fixture");
        MockDeviceFeatures {
            logs: Some(logs),
            files,
            view_tree: Some(view_tree),
            frame: Some(phone_frame()),
            input: Some(InputSupport::Ready),
            input_by_device: std::collections::HashMap::from([(
                IOS_ID.to_string(),
                InputSupport::ViewOnly {
                    reason: "Touching the iPhone screen needs a free helper tool that is not installed yet. Press Install in the box above. You can still watch the screen.".into(),
                },
            )]),
            ..MockDeviceFeatures::default()
        }
    }

    pub fn device_apps() -> Vec<DeviceApp> {
        serde_json::from_value(json!([
            {
                "id": "app:ios-simulator:com.example.travel",
                "bundleId": "com.example.travel",
                "name": "Travel Demo",
                "version": "4.12.0",
                "userInstalled": true
            },
            {
                "id": "app:ios-simulator:com.apple.mobilesafari",
                "bundleId": "com.apple.mobilesafari",
                "name": "Safari",
                "version": "18.2",
                "userInstalled": false
            }
        ]))
        .expect("device apps fixture")
    }

    /// Device inventory with a connected iOS simulator, a running Android emulator and LAN enabled.
    pub fn inventory() -> DeviceInventory {
        serde_json::from_value(json!({
            "adbAvailable": true,
            "simctlAvailable": true,
            "android": [
                {"serial": "emulator-5554", "state": "device", "kind": "emulator", "transport": "emulator", "address": null,
                 "name": "Pixel 8 API 35", "apiLevel": 35, "release": "15", "image": "google_apis", "rootable": true,
                 "connection": null},
                {"serial": "R5CT10ABCDE", "state": "device", "kind": "physical", "transport": "usb", "address": null,
                 "name": "Galaxy S24", "apiLevel": 34, "release": "14", "image": "unknown", "rootable": false,
                 "connection": null}
            ],
            "iosSimulators": [
                {"udid": "6F3A9B2C-1D4E-4A5B-8C7D-9E0F1A2B3C4D", "name": "iPhone 16 Pro", "state": "Booted", "runtime": "iOS 18.2",
                 "connection": {"proxy": {"status": "set", "value": "127.0.0.1:8899"}, "cert": {"status": "installed", "mode": "keychain"},
                                "metro": {"status": "skipped"}, "connectedAt": 1_767_229_000_000_i64}}
            ],
            "metro": {"running": false, "port": 8081, "mode": "auto"},
            "lan": {"enabled": true, "address": "192.168.1.20", "setupUrl": "http://192.168.1.20:8898/setup", "proxyPort": 8899},
            "options": {"reapply": true, "revertOnQuit": true, "autoConnect": false}
        }))
        .expect("device inventory fixture")
    }

    // --- record details -------------------------------------------------------------------

    fn msg(headers: &[(&str, &str)], body: &str) -> HttpMessage {
        HttpMessage {
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: body.to_string(),
            size: Some(body.len() as u64),
            ..Default::default()
        }
    }

    fn detail_from(row: &StateRow) -> CaptureRecord {
        CaptureRecord {
            id: row.id.clone(),
            kind: row.kind.clone(),
            is_encrypted: row.is_encrypted,
            ssl_inspected: row.ssl_inspected,
            host: row.host.clone(),
            port: row.port,
            url: row.url.clone(),
            method: row.method.clone(),
            status_code: row.status_code,
            device: row.device.clone(),
            started_at: row.started_at,
            ended_at: row.ended_at,
            duration_ms: row.duration_ms,
            state: row.state.clone(),
            event_count: row.event_count,
            application: row.application.clone(),
            client_is_local: row.client_is_local,
            device_id: row.device_id.clone(),
            device_name: row.device_name.clone(),
            pinned: Some(row.pinned),
            annotation: row.annotation.clone(),
            ..Default::default()
        }
    }

    fn timings(start: f64, connect: f64, tls: f64, server: f64, download: f64) -> TimingBreakdown {
        let request_start = start * 1000.0;
        TimingBreakdown {
            request_start: Some(request_start),
            connect_start: Some(request_start + 2.0),
            tcp_setup: Some(request_start + 2.0 + connect),
            tls_setup: Some(request_start + 2.0 + connect + tls),
            request_sent: Some(request_start + 4.0 + connect + tls),
            response_headers: Some(request_start + 4.0 + connect + tls + server),
            response_end: Some(request_start + 4.0 + connect + tls + server + download),
            connect_ms: Some(connect),
            tls_ms: Some(tls),
            server_ms: Some(server),
            request_ms: Some(2.0),
            download_ms: Some(download),
            paused_ms: None,
        }
    }

    pub fn details() -> Vec<CaptureRecord> {
        let rows = rows();
        let by_id = |id: &str| {
            rows.iter()
                .find(|r| r.id == id)
                .expect("fixture row")
                .clone()
        };
        let mut out = Vec::new();

        // Booking: JSON request and response, applied rule, timings.
        let row = by_id(REC_BOOKING);
        let mut rec = detail_from(&row);
        rec.request = Some(msg(
            &[
                ("Host", "api.travelmate.test"),
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
                ("Authorization", "Bearer demo.token.value"),
                ("User-Agent", "Travelmate/7.4.1 (iPhone; iOS 18.2)"),
                ("X-Request-Id", "req-7f3a19"),
            ],
            "{\n  \"flightId\": \"GA-402\",\n  \"passengers\": [\n    {\"name\": \"Ayu Pratama\", \"type\": \"adult\"},\n    {\"name\": \"Raka Pratama\", \"type\": \"adult\"}\n  ],\n  \"contact\": {\"email\": \"traveler@example.test\"},\n  \"currency\": \"IDR\"\n}",
        ));
        rec.response = Some(HttpMessage {
            status_code: Some(201),
            ..msg(
                &[
                    ("Content-Type", "application/json; charset=utf-8"),
                    ("Cache-Control", "no-store"),
                    ("X-Request-Id", "req-7f3a19"),
                    ("Content-Length", "212"),
                ],
                "{\n  \"bookingRef\": \"BK-20481\",\n  \"status\": \"CONFIRMED\",\n  \"total\": {\"amount\": 2500000, \"currency\": \"IDR\"},\n  \"tickets\": [\"TKT-1\", \"TKT-2\"],\n  \"expiresAt\": \"2026-01-01T12:30:00Z\"\n}",
            )
        });
        rec.timings = Some(timings(row.started_at, 18.0, 42.0, 112.0, 10.0));
        rec.request_size = Some(318);
        rec.response_size = Some(212);
        rec.applied_rules = Some(vec![streamglass_core::AppliedRule {
            rule_type: "rewrite".into(),
            id: "rw-1".into(),
            name: "Strip tracking header".into(),
            detail: Some("Removed x-tracking-id".into()),
        }]);
        rec.logs = Some(vec![
            json!({"level": "info", "message": "Booking confirmed", "at": row.started_at + 0.2}),
            json!({"level": "warn", "message": "Retry-After header missing", "at": row.started_at + 0.21}),
        ]);
        out.push(rec);

        // Search: large-ish JSON response.
        let row = by_id(REC_SEARCH);
        let mut rec = detail_from(&row);
        rec.request = Some(msg(
            &[
                ("Host", "api.travelmate.test"),
                ("Accept", "application/json"),
                ("Accept-Encoding", "gzip, br"),
            ],
            "",
        ));
        let results: Vec<Value> = (0..6)
            .map(|i| json!({"id": format!("GA-{}", 400 + i), "carrier": "Garuda Indonesia", "depart": format!("0{}:15", 5 + i),
                            "price": 1_250_000 + i * 85_000, "currency": "IDR", "stops": i % 2}))
            .collect();
        rec.response = Some(HttpMessage {
            status_code: Some(200),
            ..msg(
                &[
                    ("Content-Type", "application/json"),
                    ("Content-Encoding", "gzip"),
                    ("ETag", "\"a41-77ce\""),
                ],
                &serde_json::to_string_pretty(
                    &json!({"context": {"searchId": "SRCH-9981"}, "results": results}),
                )
                .unwrap_or_default(),
            )
        });
        rec.timings = Some(timings(row.started_at, 21.0, 38.0, 301.0, 46.0));
        out.push(rec);

        // OAuth token: form-encoded request body.
        let row = by_id(REC_FORM);
        let mut rec = detail_from(&row);
        rec.request = Some(msg(
            &[
                ("Host", "auth.travelmate.test"),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            "grant_type=password&client_id=travelmate-ios&username=traveler%40example.test&scope=bookings%20profile",
        ));
        rec.response = Some(HttpMessage {
            status_code: Some(200),
            ..msg(
                &[("Content-Type", "application/json")],
                "{\"access_token\":\"demo.access.token\",\"token_type\":\"Bearer\",\"expires_in\":3600}",
            )
        });
        rec.timings = Some(timings(row.started_at, 12.0, 31.0, 44.0, 4.0));
        out.push(rec);

        // Live SSE stream with JSON events.
        let row = by_id(REC_SSE);
        let mut rec = detail_from(&row);
        rec.request = Some(msg(
            &[
                ("Host", "events.travelmate.test"),
                ("Accept", "text/event-stream"),
            ],
            "",
        ));
        rec.response = Some(HttpMessage {
            status_code: Some(200),
            ..msg(
                &[
                    ("Content-Type", "text/event-stream"),
                    ("Cache-Control", "no-cache"),
                ],
                "",
            )
        });
        rec.is_sse = Some(true);
        rec.event_count = 12;
        rec.events = (0..12)
            .map(|i| {
                let data =
                    json!({"route": "CGK-DPS", "price": 1_250_000 - i * 5_000, "seat": 3 + i % 4})
                        .to_string();
                SseEvent {
                    event: Some(if i % 5 == 4 {
                        "heartbeat".into()
                    } else {
                        "price".into()
                    }),
                    data: Some(data.clone()),
                    id: Some(format!("{}", 100 + i)),
                    retry: None,
                    raw: Some(format!("id: {}\nevent: price\ndata: {data}\n\n", 100 + i)),
                    raw_base64: None,
                    dispatch: Some(true),
                    sequence: i as u64,
                    received_at: Some(row.started_at + 0.4 * (i as f64 + 1.0)),
                    gap_ms: Some(if i == 0 {
                        0.0
                    } else {
                        400.0 + (i % 3) as f64 * 35.0
                    }),
                    forwarded: Some(true),
                    forwarded_at: None,
                    processed_at: None,
                    timing_deferred: None,
                    extra: Map::new(),
                }
            })
            .collect();
        rec.timings = Some(timings(row.started_at, 14.0, 36.0, 120.0, 5000.0));
        out.push(rec);

        // CONNECT tunnel with a TLS failure.
        let row = by_id(REC_TLS);
        let mut rec = detail_from(&row);
        rec.error = row.error.clone();
        rec.tls_failure = row.tls_failure.clone();
        rec.capture_warning = Some("This host is not in the SSL inspection list.".into());
        rec.timings = Some(timings(row.started_at, 15.0, 0.0, 0.0, 0.0));
        out.push(rec);

        out
    }
}

// ===========================================================================================
// Off-screen harness plumbing
// ===========================================================================================

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct Shot {
    name: String,
    width: u32,
    height: u32,
    bytes: u64,
    unique_colors: usize,
}

struct Main {
    handle: AnyWindowHandle,
    root: Entity<WorkbenchRoot>,
}

struct Harness {
    cx: VisualTestAppContext,
    bridge: Arc<HarnessBridge>,
    data_dir: PathBuf,
    out_dir: PathBuf,
    filters: Vec<String>,
    shots: Vec<Shot>,
    failures: Vec<(String, String)>,
}

fn offscreen_options(kind: WindowKind, width: f32, height: f32, cx: &App) -> WindowOptions {
    let mut options = streamglass_ui::window_options(kind, cx);
    options.window_bounds = Some(WindowBounds::Windowed(Bounds {
        origin: point(px(-10000.0), px(-10000.0)),
        size: size(px(width), px(height)),
    }));
    // The scenes below deliberately render below some windows' minimum sizes (narrow layouts).
    options.window_min_size = None;
    options.focus = false;
    options.show = true;
    options
}

type Tweak = Box<dyn FnOnce(&mut AppStore)>;

impl Harness {
    fn new(
        bridge: Arc<HarnessBridge>,
        data_dir: PathBuf,
        out_dir: PathBuf,
        filters: Vec<String>,
    ) -> Self {
        let mut cx = VisualTestAppContext::with_asset_source(
            gpui_kit::platform::current_platform(false),
            Arc::new(gpui_kit::assets::AllAssets),
        );
        cx.update(|cx| {
            gpui_kit::init(cx);
            let shared: SharedBridge = bridge.clone();
            streamglass_ui::init_streamglass(shared, cx);
        });
        cx.run_until_parked();
        Self {
            cx,
            bridge,
            data_dir,
            out_dir,
            filters,
            shots: Vec::new(),
            failures: Vec::new(),
        }
    }

    fn wants(&self, name: &str) -> bool {
        self.filters.is_empty() || self.filters.iter().any(|f| name.contains(f.as_str()))
    }

    /// Reset the shared store to a fresh, synthetic, deterministic state.
    fn reset(&mut self, mode: ThemeMode, snapshot: EngineSnapshot, tweak: Tweak) {
        self.bridge.set_snapshot(snapshot.clone());
        let data_dir = self.data_dir.clone();
        let inventory = self.bridge.inventory.lock().clone();
        let mcp = self.bridge.mcp.clone();
        let catalog = self.bridge.device_catalog().ok();
        self.cx.update(|cx| {
            apply_streamglass_theme(mode, None, cx);
            let store = streamglass_ui::store(cx);
            store.update(cx, |s, cx| {
                let mut prefs = UiPreferences::default();
                prefs.theme = mode;
                prefs.onboarding_done = true;
                prefs.apply_ssl_column_first_run();
                prefs.apply_id_column_first_run();
                let mut fresh = AppStore::new(prefs, Some(data_dir));
                fresh.apply_snapshot(snapshot);
                // Never let a queued route reach the window manager (it would open on-screen windows).
                fresh.pending_routes.clear();
                fresh.device_inventory = Some(inventory);
                fresh.device_catalog = catalog;
                fresh.mcp_status = Some(mcp);
                tweak(&mut fresh);
                *s = fresh;
                cx.notify();
            });
        });
        self.cx.run_until_parked();
    }

    fn open_main(&mut self, width: f32, height: f32) -> Main {
        let (handle, root) = self.cx.update(|cx| {
            let options = offscreen_options(WindowKind::Main, width, height, cx);
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    let mut root = WorkbenchRoot::new(window, cx);
                    let inspector = cx.new(|cx| InspectorPanel::new(window, cx));
                    let overlays = cx.new(|cx| OverlayHost::new(window, cx));
                    root.mount_inspector(inspector.into(), cx);
                    root.mount_overlay_host(overlays.into(), cx);
                    root
                })
            })
            .expect("open main window")
        });
        Main { handle, root }
    }

    fn open_view<V: Render + 'static>(
        &mut self,
        kind: WindowKind,
        width: f32,
        height: f32,
        build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
    ) -> (AnyWindowHandle, Entity<V>) {
        self.cx.update(|cx| {
            let options = offscreen_options(kind, width, height, cx);
            gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| build(window, cx)))
                .expect("open window")
        })
    }

    /// Let queued tasks, the 400 ms entrance animations and async bridge reads settle, drawing
    /// every step (animations advance per drawn frame).
    fn settle(&mut self, handle: AnyWindowHandle) {
        self.cx.run_until_parked();
        for _ in 0..14 {
            std::thread::sleep(Duration::from_millis(50));
            self.cx.advance_clock(Duration::from_millis(50));
            self.cx.run_until_parked();
            self.draw(handle);
        }
        self.cx.advance_clock(Duration::from_millis(400));
        self.cx.run_until_parked();
        self.draw(handle);
    }

    fn draw(&mut self, handle: AnyWindowHandle) {
        let _ = self
            .cx
            .update_window(handle, |_, window, cx| window.draw(cx).clear(cx));
    }

    fn close(&mut self, handle: AnyWindowHandle) {
        let _ = self
            .cx
            .update_window(handle, |_, window, _| window.remove_window());
        self.cx.run_until_parked();
    }

    fn shoot(&mut self, name: &str, handle: AnyWindowHandle) -> Result<(), String> {
        self.settle(handle);
        let image = self
            .cx
            .update_window(handle, |_, window, cx| {
                window.draw(cx).clear(cx);
                window.render_to_image()
            })
            .map_err(|e| format!("update_window: {e}"))?
            .map_err(|e| format!("render_to_image: {e}"))?;
        let (w, h) = image.dimensions();
        if w == 0 || h == 0 {
            return Err(format!("empty image {w}x{h}"));
        }
        let mut colors = HashSet::new();
        for (i, pixel) in image.pixels().enumerate() {
            if i % 5 == 0 {
                colors.insert(pixel.0);
            }
        }
        if colors.len() < 8 {
            return Err(format!(
                "image looks blank ({} sampled colors)",
                colors.len()
            ));
        }
        if name.starts_with("snap-") {
            check_snapshot(name, w, h, image.as_raw())?;
        }
        let path = self.out_dir.join(format!("{name}.png"));
        image
            .save(&path)
            .map_err(|e| format!("save {}: {e}", path.display()))?;
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        println!(
            "  ✓ {name}.png  {w}x{h}  {} KiB  {} colors",
            bytes / 1024,
            colors.len()
        );
        self.shots.push(Shot {
            name: name.to_string(),
            width: w,
            height: h,
            bytes,
            unique_colors: colors.len(),
        });
        Ok(())
    }

    /// Run one scene when it matches the CLI filters.
    fn scene(&mut self, name: &str, run: impl FnOnce(&mut Self) -> Result<(), String>) {
        if !self.wants(name) {
            return;
        }
        println!("  Rendering {name}");
        if let Err(error) = run(self) {
            println!("  ✗ {name}: {error}");
            self.failures.push((name.to_string(), error));
        }
    }

    /// A main-window scene.
    #[allow(clippy::too_many_arguments)]
    fn main_scene(
        &mut self,
        name: &str,
        (width, height): (f32, f32),
        mode: ThemeMode,
        snapshot: EngineSnapshot,
        tweak: impl FnOnce(&mut AppStore) + 'static,
        post: impl FnOnce(&mut Self, &Main),
    ) {
        self.scene(name, |h| {
            h.reset(mode, snapshot, Box::new(tweak));
            let main = h.open_main(width, height);
            h.cx.run_until_parked();
            post(h, &main);
            let result = h.shoot(name, main.handle);
            h.close(main.handle);
            result
        });
    }

    /// A utility-window scene with a plain view.
    #[allow(clippy::too_many_arguments)]
    fn view_scene<V: Render + 'static>(
        &mut self,
        name: &str,
        kind: WindowKind,
        (width, height): (f32, f32),
        mode: ThemeMode,
        snapshot: EngineSnapshot,
        tweak: impl FnOnce(&mut AppStore) + 'static,
        build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
        post: impl FnOnce(&mut Self, AnyWindowHandle, &Entity<V>),
    ) {
        self.scene(name, |h| {
            h.reset(mode, snapshot, Box::new(tweak));
            let (handle, view) = h.open_view(kind, width, height, build);
            h.cx.run_until_parked();
            post(h, handle, &view);
            let result = h.shoot(name, handle);
            h.close(handle);
            result
        });
    }
}

fn select(store: &mut AppStore, ids: &[&str], focused: &str) {
    store.selection.selected_ids = ids.iter().map(|s| s.to_string()).collect();
    store.selection.anchor_id = Some(focused.to_string());
    store.selection.focused_id = Some(focused.to_string());
}

fn run_scenes(h: &mut Harness) {
    use fixtures::{IOS_ID, REC_BOOKING, REC_FORM, REC_SEARCH, REC_SSE, REC_TLS};
    let dark = ThemeMode::Dark;
    let pop = fixtures::populated_snapshot;
    let empty = fixtures::empty_snapshot;
    let main_size = (1440.0, 860.0);

    // --- main window ------------------------------------------------------------------------
    h.main_scene(
        "01-main-empty-dark",
        main_size,
        dark,
        empty(),
        |_| {},
        |_, _| {},
    );
    h.main_scene(
        "02-main-empty-hscrolled",
        (1000.0, 760.0),
        dark,
        empty(),
        |s| {
            s.prefs.columns = ColumnId::ALL.to_vec();
            for (column, width) in [
                (ColumnId::Request, 520),
                (ColumnId::Path, 460),
                (ColumnId::Host, 340),
                (ColumnId::Application, 260),
            ] {
                s.prefs.column_widths.insert(column, width);
            }
        },
        |h, main| {
            h.cx.simulate_event(
                main.handle,
                ScrollEvent {
                    position: point(px(400.0), px(98.0)),
                    delta: ScrollDelta::Pixels(point(px(-900.0), px(0.0))),
                    modifiers: Modifiers::default(),
                    ..Default::default()
                },
            );
        },
    );
    h.main_scene(
        "03-main-empty-narrow",
        (820.0, 700.0),
        dark,
        empty(),
        |_| {},
        |_, _| {},
    );
    h.main_scene(
        "04-main-populated-dark",
        main_size,
        dark,
        pop(),
        |s| select(s, &[REC_BOOKING], REC_BOOKING),
        |_, _| {},
    );
    h.main_scene(
        "05-main-populated-light",
        main_size,
        ThemeMode::Light,
        pop(),
        |s| select(s, &[REC_BOOKING], REC_BOOKING),
        |_, _| {},
    );
    h.main_scene(
        "06-main-inspector-below",
        main_size,
        dark,
        pop(),
        |s| {
            select(s, &[REC_BOOKING], REC_BOOKING);
            s.prefs.inspector_position = InspectorPosition::Below;
        },
        |_, _| {},
    );
    h.main_scene(
        "07-main-narrow-860",
        (860.0, 700.0),
        dark,
        pop(),
        |s| select(s, &[REC_BOOKING], REC_BOOKING),
        |_, _| {},
    );
    h.main_scene(
        "08-main-narrow-700",
        (700.0, 680.0),
        dark,
        pop(),
        |s| select(s, &[REC_BOOKING], REC_BOOKING),
        |_, _| {},
    );
    h.main_scene(
        "09-main-sidebar-rail",
        main_size,
        dark,
        pop(),
        |s| {
            select(s, &[REC_BOOKING], REC_BOOKING);
            s.prefs.sidebar_pinned = false;
        },
        |_, _| {},
    );
    h.main_scene(
        "10-main-filter-bar",
        main_size,
        dark,
        pop(),
        |s| {
            select(s, &[REC_BOOKING], REC_BOOKING);
            let search = &mut s.filters.search;
            search.open = true;
            search.scope = SearchScope::Url;
            search.mode = MatchMode::Contains;
            search.text = "bookings".into();
            search.conditions.push(ExtraCondition {
                joiner: Joiner::And,
                scope: SearchScope::Url,
                mode: MatchMode::Contains,
                text: "BK-".into(),
            });
            let ids: HashSet<String> = s
                .snapshot
                .records
                .iter()
                .filter(|r| r.url.contains("bookings") && r.url.contains("BK-"))
                .map(|r| r.id.clone())
                .collect();
            s.filters.search.matching_ids = Some(ids);
        },
        |_, _| {},
    );
    for (name, width) in [
        ("11-main-customize-device-216", 216.0),
        ("11b-main-customize-device-180", 180.0),
    ] {
        h.main_scene(
            name,
            main_size,
            dark,
            pop(),
            move |s| {
                select(s, &[REC_BOOKING], REC_BOOKING);
                s.prefs.sidebar_width = width;
                // The Devices section is collapsed by default; open it so the row editor is visible.
                s.prefs.sidebar_sections.devices = true;
                s.prefs.device_labels.insert(
                    IOS_ID.into(),
                    DeviceLabel {
                        name: "QA iPhone".into(),
                        color: "#4f9cff".into(),
                        icon: DeviceIcon::Ios,
                    },
                );
            },
            |h, main| {
                let sidebar = h.cx.read(|cx| main.root.read(cx).harness_sidebar().clone());
                h.cx.update_window(main.handle, |_, window, cx| {
                    sidebar.update(cx, |sb, cx| {
                        sb.harness_open_editor(IOS_ID.to_string(), window, cx)
                    });
                })
                .ok();
                h.cx.run_until_parked();
            },
        );
    }
    h.main_scene(
        "12-main-bulk-and-columns",
        main_size,
        dark,
        pop(),
        |s| {
            let ids = ["rec-0001", "rec-0002", "rec-0003", "rec-0011", "rec-0012"];
            select(s, &ids, "rec-0012");
        },
        |h, main| {
            h.cx.update(|cx| traffic_table::open_column_menu(None, cx));
            h.cx.run_until_parked();
            let _ = main;
        },
    );
    h.main_scene(
        "13-main-domain-expanded",
        main_size,
        dark,
        pop(),
        |s| select(s, &[REC_BOOKING], REC_BOOKING),
        |h, main| {
            let sidebar = h.cx.read(|cx| main.root.read(cx).harness_sidebar().clone());
            let nodes =
                h.cx.read(|cx| streamglass_ui::store(cx).read(cx).domain_tree_items());
            let ids: Vec<String> = nodes
                .iter()
                .filter(|n| n.host.starts_with("api.") || n.host.starts_with("cdn."))
                .map(domain_node_id)
                .collect();
            h.cx.update(|cx| {
                for id in ids {
                    sidebar.update(cx, |sb, cx| sb.harness_toggle_expanded(id, cx));
                }
            });
            h.cx.run_until_parked();
        },
    );

    // --- inspector tabs (main window, row selected) ---------------------------------------
    let inspector = |name: &'static str, row: &'static str, tab: InspectorTab| (name, row, tab);
    for (name, row, tab) in [
        inspector("14-inspector-overview", REC_BOOKING, InspectorTab::Overview),
        inspector(
            "15-inspector-request-json",
            REC_BOOKING,
            InspectorTab::Request,
        ),
        inspector(
            "16-inspector-response-json",
            REC_SEARCH,
            InspectorTab::Response,
        ),
        inspector("17-inspector-request-form", REC_FORM, InspectorTab::Request),
        inspector("18-inspector-events-sse", REC_SSE, InspectorTab::Events),
        inspector("19-inspector-console", REC_BOOKING, InspectorTab::Console),
        inspector(
            "20-inspector-tunnel-tls-failure",
            REC_TLS,
            InspectorTab::Overview,
        ),
    ] {
        h.main_scene(
            name,
            main_size,
            dark,
            pop(),
            move |s| {
                select(s, &[row], row);
                s.inspector_tab = tab;
            },
            |_, _| {},
        );
    }
    h.view_scene(
        "21-detached-inspector",
        WindowKind::DetachedInspector,
        (1100.0, 940.0),
        dark,
        pop(),
        |_| {},
        |window, cx| DetachedInspectorWindow::new(REC_BOOKING.to_string(), window, cx),
        |_, _, _| {},
    );

    // --- rule windows -----------------------------------------------------------------------
    h.view_scene(
        "22-breakpoints-list",
        WindowKind::Breakpoints,
        (1040.0, 760.0),
        dark,
        pop(),
        |_| {},
        |window, cx| RuleEditorWindow::new(RuleEditorMode::Breakpoints, None, window, cx),
        |_, _, _| {},
    );
    h.view_scene(
        "23-breakpoints-split-detail",
        WindowKind::Breakpoints,
        (1040.0, 760.0),
        dark,
        pop(),
        |_| {},
        |window, cx| RuleEditorWindow::new(RuleEditorMode::Breakpoints, None, window, cx),
        |h, handle, view| {
            let view = view.clone();
            let _ = h.cx.update_window(handle, |_, window, cx| {
                view.update(cx, |v, cx| v.harness_begin_edit("bp-1", window, cx))
            });
            h.cx.run_until_parked();
        },
    );
    h.view_scene(
        "24-breakpoints-seeded",
        WindowKind::Breakpoints,
        (1040.0, 760.0),
        dark,
        pop(),
        |_| {},
        |window, cx| {
            RuleEditorWindow::new(
                RuleEditorMode::Breakpoints,
                Some(REC_BOOKING.to_string()),
                window,
                cx,
            )
        },
        |_, _, _| {},
    );
    h.view_scene(
        "25-scripts-list",
        WindowKind::Scripts,
        (1040.0, 820.0),
        dark,
        pop(),
        |_| {},
        |window, cx| RuleEditorWindow::new(RuleEditorMode::Scripts, None, window, cx),
        |_, _, _| {},
    );
    h.view_scene(
        "26-scripts-split-detail",
        WindowKind::Scripts,
        (1040.0, 820.0),
        dark,
        pop(),
        |_| {},
        |window, cx| RuleEditorWindow::new(RuleEditorMode::Scripts, None, window, cx),
        |h, handle, view| {
            let view = view.clone();
            let _ = h.cx.update_window(handle, |_, window, cx| {
                view.update(cx, |v, cx| v.harness_begin_edit("js-1", window, cx))
            });
            h.cx.run_until_parked();
        },
    );
    h.view_scene(
        "27-paused-window",
        WindowKind::Paused,
        (1400.0, 900.0),
        dark,
        {
            let mut snapshot = pop();
            snapshot.pending = fixtures::pending_gates();
            std::sync::Arc::make_mut(&mut snapshot.settings)
                .settings
                .capture_paused = false;
            snapshot
        },
        |_| {},
        |window, cx| {
            let mut view = PausedWindow::new(window, cx);
            view.select_gate("gate-aaaa", window, cx);
            view
        },
        |_, _, _| {},
    );

    // --- settings ---------------------------------------------------------------------------
    for (name, section, mode, size) in [
        (
            "28-settings-proxy",
            SettingsSection::Proxy,
            dark,
            (860.0, 700.0),
        ),
        (
            "29-settings-tls",
            SettingsSection::Tls,
            dark,
            (860.0, 700.0),
        ),
        (
            "30-settings-storage",
            SettingsSection::Storage,
            dark,
            (860.0, 700.0),
        ),
        (
            "30b-settings-export",
            SettingsSection::Export,
            dark,
            (860.0, 700.0),
        ),
        (
            "31-settings-agent",
            SettingsSection::Agent,
            dark,
            (860.0, 700.0),
        ),
        (
            "32-settings-appearance",
            SettingsSection::Appearance,
            ThemeMode::Light,
            (860.0, 700.0),
        ),
        (
            "33-settings-narrow",
            SettingsSection::Proxy,
            dark,
            (580.0, 680.0),
        ),
    ] {
        h.view_scene(
            name,
            WindowKind::Settings,
            size,
            mode,
            pop(),
            |_| {},
            move |window, cx| SettingsWindow::new(Some(section), window, cx),
            |_, _, _| {},
        );
    }

    // --- connect a device & about -----------------------------------------------------------
    for (name, page) in [
        ("34-connect-mac", SetupPage::Mac),
        ("35-connect-ios-device", SetupPage::IosDevice),
        ("36-connect-ios-simulator", SetupPage::IosSimulator),
        ("37-connect-android-device", SetupPage::AndroidDevice),
        ("38-connect-android-emu", SetupPage::AndroidEmulator),
    ] {
        h.view_scene(
            name,
            WindowKind::ConnectDevice,
            (860.0, 760.0),
            dark,
            pop(),
            |_| {},
            move |window, cx| ConnectDeviceWindow::new(Some(page), window, cx),
            |_, _, _| {},
        );
    }
    h.view_scene(
        "39-about-window",
        WindowKind::About,
        (380.0, 560.0),
        dark,
        pop(),
        |_| {},
        AboutWindow::new,
        |_, _, _| {},
    );

    // --- tools window (one scene per tool) --------------------------------------------------
    let tool_names: [(&str, ToolId); 19] = [
        ("40-tools-map-local", ToolId::MapLocal),
        ("41-tools-map-remote", ToolId::MapRemote),
        ("42-tools-rewrite", ToolId::Rewrite),
        ("43-tools-block", ToolId::Block),
        ("44-tools-network-conditioner", ToolId::NetworkConditioner),
        ("45-tools-sessions", ToolId::Sessions),
        ("46-tools-journeys", ToolId::Journeys),
        ("47-tools-custom-fields", ToolId::CustomFields),
        ("48-tools-assertions", ToolId::Assertions),
        ("49-tools-repeat", ToolId::Repeat),
        ("50-tools-saved-filters", ToolId::SavedFilters),
        ("51-tools-notes", ToolId::Notes),
        ("52-tools-compare", ToolId::Compare),
        ("53-tools-replay", ToolId::Replay),
        ("54-tools-scenarios", ToolId::Scenarios),
        ("55-tools-create-mock", ToolId::CreateMock),
        ("56-tools-share", ToolId::Share),
        ("57-tools-workspaces", ToolId::Workspaces),
        ("58-tools-codecs", ToolId::Codecs),
    ];
    for (name, tool) in tool_names {
        h.view_scene(
            name,
            WindowKind::Tools,
            (1100.0, 780.0),
            dark,
            pop(),
            |s| select(s, &[REC_BOOKING], REC_BOOKING),
            move |window, cx| {
                let mut view = ToolsWindow::new(Some(tool), window, cx);
                if matches!(
                    tool,
                    ToolId::Replay
                        | ToolId::CreateMock
                        | ToolId::Share
                        | ToolId::Notes
                        | ToolId::Compare
                ) {
                    view.route(Some(tool), Some(REC_BOOKING.to_string()), window, cx);
                }
                view
            },
            |_, _, _| {},
        );
    }
    h.view_scene(
        "59-tools-narrow",
        WindowKind::Tools,
        (720.0, 700.0),
        dark,
        pop(),
        |_| {},
        |window, cx| ToolsWindow::new(Some(ToolId::MapLocal), window, cx),
        |_, _, _| {},
    );

    // --- overlays (main window) -------------------------------------------------------------
    let overlay = |h: &mut Harness,
                   name: &str,
                   snapshot: EngineSnapshot,
                   tweak: Box<dyn FnOnce(&mut AppStore)>,
                   post: Box<dyn FnOnce(&mut Harness, &Main)>| {
        h.main_scene(
            name,
            main_size,
            dark,
            snapshot,
            move |s| {
                select(s, &[REC_BOOKING], REC_BOOKING);
                tweak(s);
            },
            move |h, main| post(h, main),
        );
    };
    overlay(
        h,
        "60-overlay-command-palette",
        pop(),
        Box::new(|s| s.overlay = ActiveOverlay::CommandPalette),
        Box::new(|_, _| {}),
    );
    overlay(
        h,
        "61-overlay-shortcut-sheet",
        pop(),
        Box::new(|s| s.overlay = ActiveOverlay::ShortcutSheet),
        Box::new(|_, _| {}),
    );
    overlay(
        h,
        "62-overlay-onboarding-0",
        pop(),
        Box::new(|s| s.overlay = ActiveOverlay::Onboarding),
        Box::new(|_, _| {}),
    );
    overlay(
        h,
        "63-overlay-onboarding-3",
        pop(),
        Box::new(|s| s.overlay = ActiveOverlay::Onboarding),
        Box::new(|h, main| {
            h.settle(main.handle);
            h.cx.simulate_keystrokes(main.handle, "right right right");
        }),
    );
    overlay(
        h,
        "64-overlay-walkthrough",
        pop(),
        Box::new(|s| s.overlay = ActiveOverlay::Walkthrough),
        Box::new(|_, _| {}),
    );
    overlay(
        h,
        "65-overlay-confirm-clear",
        pop(),
        Box::new(|_| {}),
        Box::new(|h, main| {
            h.cx.update(|cx| {
                streamglass_ui::overlays::confirm(
                    streamglass_ui::overlays::ConfirmRequest::new(
                        "Delete all captured requests?",
                        "Delete",
                    )
                    .message("This cannot be undone.")
                    .danger(),
                    |_, _, _| {},
                    cx,
                );
            });
            h.settle(main.handle);
        }),
    );
    overlay(
        h,
        "66-overlay-toast-undo",
        pop(),
        Box::new(|s| {
            s.request_delete(vec!["rec-0013".into(), "rec-0014".into()]);
        }),
        Box::new(|_, _| {}),
    );
    overlay(
        h,
        "67-overlay-mcp-approval",
        pop(),
        Box::new(|s| s.approvals = vec![fixtures::approval()]),
        Box::new(|_, _| {}),
    );
    {
        let mut snapshot = pop();
        snapshot.lan_requests = vec![fixtures::lan_request()];
        overlay(
            h,
            "68-overlay-lan-prompt",
            snapshot,
            Box::new(|_| {}),
            Box::new(|_, _| {}),
        );
    }

    // --- hover states (best effort) ---------------------------------------------------------
    for (name, x) in [
        ("14b-toolbar-hover-scripts", 1270.0_f32),
        ("14c-toolbar-hover-breakpoints", 1238.0_f32),
    ] {
        h.main_scene(
            name,
            main_size,
            dark,
            pop(),
            |s| select(s, &[REC_BOOKING], REC_BOOKING),
            move |h, main| {
                h.settle(main.handle);
                h.cx.simulate_mouse_move(
                    main.handle,
                    point(px(x), px(25.0)),
                    None,
                    Modifiers::default(),
                );
                h.cx.advance_clock(Duration::from_millis(700));
                h.cx.run_until_parked();
            },
        );
    }
    h.main_scene(
        "14d-toolbar-hover-switch",
        main_size,
        dark,
        pop(),
        |s| select(s, &[REC_BOOKING], REC_BOOKING),
        |h, main| {
            h.settle(main.handle);
            // Expand Scripts, then move onto Breakpoints (shifted left by expanded Scripts).
            h.cx.simulate_mouse_move(
                main.handle,
                point(px(1270.0), px(25.0)),
                None,
                Modifiers::default(),
            );
            h.cx.advance_clock(Duration::from_millis(250));
            h.cx.run_until_parked();
            h.draw(main.handle);
            h.cx.simulate_mouse_move(
                main.handle,
                point(px(1195.0), px(25.0)),
                None,
                Modifiers::default(),
            );
            h.cx.advance_clock(Duration::from_millis(700));
            h.cx.run_until_parked();
        },
    );
}

/// Compare a `snap-*` screenshot with its committed fingerprint (`SG_SNAPSHOT_DIR`), or write
/// it when `SG_SNAPSHOT_UPDATE` is set. Without `SG_SNAPSHOT_DIR` nothing is checked.
fn check_snapshot(name: &str, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    use streamglass_ui::snapshot::Fingerprint;
    let Some(dir) = std::env::var_os("SG_SNAPSHOT_DIR").map(PathBuf::from) else {
        return Ok(());
    };
    let print = Fingerprint::from_rgba(width as usize, height as usize, rgba)
        .map_err(|error| format!("{error:?}"))?;
    let path = dir.join(format!("{name}.fp"));
    if std::env::var_os("SG_SNAPSHOT_UPDATE").is_some() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        return std::fs::write(&path, print.to_text())
            .map_err(|e| format!("write {}: {e}", path.display()));
    }
    let stored = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "no committed fingerprint at {}; run with SG_SNAPSHOT_UPDATE=1 to create it",
            path.display()
        )
    })?;
    let expected = Fingerprint::from_text(&stored).map_err(|error| format!("{error:?}"))?;
    let diff = print.compare(&expected);
    if diff.is_within_tolerance() {
        Ok(())
    } else {
        Err(format!(
            "layout changed: average {:.2}, worst cell {} at column {} row {}",
            diff.mean, diff.worst_cell, diff.worst_at.0, diff.worst_at.1
        ))
    }
}

/// Every device section on iPhone and Android, in light and dark, at a small and a large
/// window, with the device tools on, plus the Network view with them off.
fn snapshot_scenes(h: &mut Harness) {
    use fixtures::{ANDROID_ID, IOS_ID};
    let platforms = [("ios", IOS_ID), ("android", ANDROID_ID)];
    let themes = [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)];
    let sizes = [("small", (860.0, 600.0)), ("large", (1480.0, 940.0))];
    for (platform, device) in platforms {
        for (theme, mode) in themes {
            for (size_name, size) in sizes {
                for (tools, section) in ShellSection::ALL
                    .into_iter()
                    .map(|section| (true, section))
                    .chain([(false, ShellSection::Network)])
                {
                    let tools_tag = if tools { "on" } else { "off" };
                    let name = format!(
                        "snap-{platform}-{theme}-{size_name}-{tools_tag}-{}",
                        section.as_str()
                    );
                    h.main_scene(
                        &name,
                        size,
                        mode,
                        fixtures::populated_snapshot(),
                        move |s| {
                            s.device_shell_override = Some(tools);
                            s.filters.device = Some(device.to_string());
                            s.prefs.device_shell.section = section;
                            if matches!(section, ShellSection::Storage | ShellSection::Profiler)
                                && device == IOS_ID
                            {
                                s.filters.application =
                                    Some("app:ios-simulator:com.example.travel".into());
                            }
                            if section == ShellSection::Profiler && device == ANDROID_ID {
                                s.filters.application =
                                    Some("app:android:com.example.travel".into());
                            }
                        },
                        |h, main| h.settle(main.handle),
                    );
                }
            }
        }
    }
}

/// A tools card on the page background, for the install-button scenes.
struct ToolsFrame(Entity<streamglass_ui::workbench::tools_card::ToolsCard>);

impl Render for ToolsFrame {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = streamglass_ui::theme::ActiveStreamglassTheme::palette(cx);
        div()
            .size_full()
            .p(px(32.))
            .bg(palette.bg.to_hsla())
            .child(self.0.clone())
    }
}

/// Each state of the tools card, in light and dark at a small and a large width.
fn tool_scenes(h: &mut Harness) {
    use std::collections::HashMap;
    use streamglass_platform::tooling::{
        InstallFacts, InstallOutcome, Tool, ToolReport, ToolState, install_plan,
    };
    use streamglass_ui::workbench::tools_plan::{Progress, finished_message};
    let facts = |brew: bool, clt: bool| InstallFacts {
        brew: brew.then(|| "/opt/homebrew/bin/brew".to_string()),
        command_line_tools: clt,
    };
    let missing = |tool: Tool, f: &InstallFacts| ToolReport {
        tool,
        state: ToolState::Missing,
        plan: Some(install_plan(tool, f)),
    };
    let ready = |tool: Tool| ToolReport {
        tool,
        state: ToolState::Ready,
        plan: None,
    };
    type Case = (
        &'static str,
        Vec<Tool>,
        Vec<ToolReport>,
        HashMap<Tool, Progress>,
    );
    let cases: Vec<Case> = vec![
        (
            "android-missing",
            vec![Tool::AndroidTools],
            vec![missing(Tool::AndroidTools, &facts(true, true))],
            HashMap::new(),
        ),
        (
            "android-no-homebrew",
            vec![Tool::AndroidTools],
            vec![missing(Tool::AndroidTools, &facts(false, true))],
            HashMap::new(),
        ),
        (
            "installing",
            vec![Tool::AndroidTools],
            vec![missing(Tool::AndroidTools, &facts(true, true))],
            HashMap::from([(Tool::AndroidTools, Progress::Installing)]),
        ),
        (
            "installed",
            vec![Tool::AndroidTools],
            vec![ready(Tool::AndroidTools)],
            HashMap::from([(
                Tool::AndroidTools,
                Progress::Finished(finished_message(&InstallOutcome::Installed)),
            )]),
        ),
        (
            "failed",
            vec![Tool::Idb],
            vec![missing(Tool::Idb, &facts(true, true))],
            HashMap::from([(
                Tool::Idb,
                Progress::Failed(
                    "Installing iPhone touch tool did not work. You can press the button to try again, or install it yourself from the download page. Details: Error: no network".into(),
                ),
            )]),
        ),
        (
            "apple-dialog",
            vec![Tool::AppleTools],
            vec![missing(Tool::AppleTools, &facts(true, false))],
            HashMap::new(),
        ),
        (
            "apple-xcode",
            vec![Tool::AppleTools],
            vec![missing(Tool::AppleTools, &facts(true, true))],
            HashMap::new(),
        ),
    ];
    let themes = [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)];
    let sizes = [("small", (860.0, 480.0)), ("large", (1480.0, 400.0))];
    for (case, wanted, reports, progress) in cases {
        for (theme, mode) in themes {
            for (size_name, size) in sizes {
                let (wanted, reports, progress) =
                    (wanted.clone(), reports.clone(), progress.clone());
                let apple = wanted
                    .iter()
                    .any(|t| t.family() == streamglass_platform::tooling::ToolFamily::Apple);
                let device = if apple {
                    fixtures::IOS_ID
                } else {
                    fixtures::ANDROID_ID
                };
                h.view_scene(
                    &format!("snap-tools-{case}-{theme}-{size_name}"),
                    WindowKind::Main,
                    size,
                    mode,
                    fixtures::populated_snapshot(),
                    move |s| {
                        s.device_shell_override = Some(true);
                        s.filters.device = Some(device.to_string());
                    },
                    move |_, cx| {
                        let card = cx.new(|_| {
                            streamglass_ui::workbench::tools_card::ToolsCard::with_state(
                                wanted, reports, progress,
                            )
                        });
                        ToolsFrame(card)
                    },
                    |h, handle, _| h.settle(handle),
                );
            }
        }
    }
}

/// A profiler page on the page background, holding fixed readings.
struct ProfilerFrame(Entity<streamglass_ui::workbench::panels::profiler::ProfilerPanel>);

impl Render for ProfilerFrame {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.0.clone())
    }
}

/// The profiler with a full history: steady use, growing memory, and an app that can't be read.
fn profiler_scenes(h: &mut Harness) {
    use streamglass_platform::device_control::ProfileSample;
    use streamglass_ui::workbench::profile_plan::{History, Snapshot};
    const MB: u64 = 1024 * 1024;
    let readings = |memory: Box<dyn Fn(usize) -> u64>, smooth: Option<f32>| {
        History::from_samples((0..60).map(|i| ProfileSample {
            cpu_percent: 8. + ((i * 7) % 23) as f32 + if (20..28).contains(&i) { 40. } else { 0. },
            memory_bytes: memory(i),
            smooth_percent: smooth,
        }))
    };
    type Make = Box<dyn Fn() -> (History, Option<Snapshot>, Option<f32>, u32, Option<String>)>;
    let cases: Vec<(&str, Make)> = vec![
        (
            "steady",
            Box::new(move || {
                let h = readings(Box::new(|i| (180 + (i as u64 * 5) % 9) * MB), Some(91.3));
                (h, Some(Snapshot { bytes: 176 * MB }), Some(91.3), 0, None)
            }),
        ),
        (
            "growing",
            Box::new(move || {
                let h = readings(Box::new(|i| (150 + i as u64 * 2) * MB), Some(88.0));
                (h, None, Some(88.0), 0, None)
            }),
        ),
        (
            "trouble",
            Box::new(|| {
                (
                    History::default(),
                    None,
                    None,
                    3,
                    Some(
                        "com.example.travel is not running. Open the app on the device first."
                            .into(),
                    ),
                )
            }),
        ),
    ];
    let themes = [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)];
    let sizes = [("small", (860.0, 640.0)), ("large", (1480.0, 940.0))];
    for (case, make) in &cases {
        for (platform, device, prefix) in [
            (
                "ios",
                fixtures::IOS_ID,
                "app:ios-simulator:com.example.travel",
            ),
            (
                "android",
                fixtures::ANDROID_ID,
                "app:android:com.example.travel",
            ),
        ] {
            for (theme, mode) in themes {
                for (size_name, size) in sizes {
                    let (history, snapshot, smooth, failures, error) = make();
                    let smooth = if platform == "ios" { None } else { smooth };
                    h.view_scene(
                        &format!("snap-profiler-{case}-{platform}-{theme}-{size_name}"),
                        WindowKind::Main,
                        size,
                        mode,
                        fixtures::populated_snapshot(),
                        move |s| {
                            s.device_shell_override = Some(true);
                            s.filters.device = Some(device.to_string());
                            s.filters.application = Some(prefix.to_string());
                            s.prefs.device_shell.section = ShellSection::Profiler;
                        },
                        move |_, cx| {
                            let panel = cx.new(|_| {
                                streamglass_ui::workbench::panels::profiler::ProfilerPanel::with_readings(
                                    history, snapshot, smooth, failures, error,
                                )
                            });
                            ProfilerFrame(panel)
                        },
                        |h, handle, _| h.settle(handle),
                    );
                }
            }
        }
    }
}

fn shell_scenes(h: &mut Harness) {
    use fixtures::{ANDROID_ID, IOS_ID};
    let main_size = (1440.0, 860.0);
    let contexts: [(&str, Option<&'static str>, ThemeMode); 3] = [
        ("ios-dark", Some(IOS_ID), ThemeMode::Dark),
        ("ios-light", Some(IOS_ID), ThemeMode::Light),
        ("android-dark", Some(ANDROID_ID), ThemeMode::Dark),
    ];
    for (tag, device, mode) in contexts {
        for section in ShellSection::ALL {
            let name = format!("shell-{tag}-{}", section.as_str());
            h.main_scene(
                &name,
                main_size,
                mode,
                fixtures::populated_snapshot(),
                move |s| {
                    s.device_shell_override = Some(true);
                    s.filters.device = device.map(str::to_string);
                    s.prefs.device_shell.section = section;
                    if section == ShellSection::Storage && device == Some(IOS_ID) {
                        s.filters.application = Some("app:ios-simulator:com.example.travel".into());
                    }
                },
                |h, main| h.settle(main.handle),
            );
        }
    }
    for (name, device, size) in [
        ("shell-all-devices-overview", None, main_size),
        ("shell-this-mac-overview", Some("127.0.0.1"), main_size),
        ("shell-ios-narrow-overview", Some(IOS_ID), (900.0, 700.0)),
        ("shell-ios-narrow-simulate", Some(IOS_ID), (900.0, 700.0)),
    ] {
        let section = if name.ends_with("simulate") {
            ShellSection::Simulate
        } else {
            ShellSection::Overview
        };
        h.main_scene(
            name,
            size,
            ThemeMode::Dark,
            fixtures::populated_snapshot(),
            move |s| {
                s.device_shell_override = Some(true);
                s.filters.device = device.map(str::to_string);
                s.prefs.device_shell.section = section;
            },
            |h, main| h.settle(main.handle),
        );
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(out_dir) = args.next().map(PathBuf::from) else {
        eprintln!("usage: screenshot_harness <output_dir> [scene-name-filter...]");
        std::process::exit(2);
    };
    let filters: Vec<String> = args.collect();
    if let Err(error) = std::fs::create_dir_all(&out_dir) {
        eprintln!("cannot create {}: {error}", out_dir.display());
        std::process::exit(2);
    }

    // Private, throw-away `userData` for the synthetic bridge (preferences are written here).
    let temp = TempDir(std::env::temp_dir().join(format!(
        "streamglass-screenshot-harness-{}",
        std::process::id()
    )));
    std::fs::create_dir_all(&temp.0).expect("temp data dir");

    let bridge = Arc::new(HarnessBridge::new(temp.0.clone()));
    let mut harness = Harness::new(bridge, temp.0.clone(), out_dir.clone(), filters);
    println!(
        "Capturing off-screen Metal screenshots into {}",
        out_dir.display()
    );
    run_scenes(&mut harness);
    shell_scenes(&mut harness);
    snapshot_scenes(&mut harness);
    tool_scenes(&mut harness);
    profiler_scenes(&mut harness);

    println!(
        "\n{} screenshots, {} failures",
        harness.shots.len(),
        harness.failures.len()
    );
    for shot in &harness.shots {
        println!(
            "  {:<40} {:>5}x{:<5} {:>6} KiB {:>6} colors",
            shot.name,
            shot.width,
            shot.height,
            shot.bytes / 1024,
            shot.unique_colors
        );
    }
    for (name, error) in &harness.failures {
        println!("  FAILED {name}: {error}");
    }
    let failed = !harness.failures.is_empty() || harness.shots.is_empty();
    drop(harness);
    drop(temp);
    std::process::exit(i32::from(failed));
}
