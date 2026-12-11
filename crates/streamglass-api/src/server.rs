//! Axum router assembly, API configuration, shared state, and listener serving.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::routing;
use axum::{Json, Router, middleware};
use parking_lot::Mutex;
use serde::Serialize;
use streamglass_core::DEFAULT_MANAGEMENT_PORT;
use streamglass_core::security;
use streamglass_platform::device_control::DeviceHub;
use streamglass_proxy::{ProxyRuntime, SharedProxyState};
use tokio::net::TcpListener;

use crate::auth;
use crate::error::ApiError;
use crate::routes_devices;
use crate::routes_records;
use crate::routes_rules;
use crate::routes_sessions;
use crate::routes_state;
use crate::routes_tools;
use crate::ws;

/// Default management API payload limit (`48 MiB`, matching `backend/api.py:52`).
pub const DEFAULT_MAX_BODY_BYTES: usize = 48 * 1024 * 1024;

/// Configuration for the Streamglass management HTTP/WebSocket API.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Loopback TCP port bound by the management listener.
    pub port: u16,
    /// Shared bearer token required on every authenticated management request.
    pub token: String,
    /// Whether Vite dev-server origin (`:5173`) is allowed in CORS checks.
    pub allow_dev_origin: bool,
    /// Optional HMAC-SHA256 secret used to verify MCP breakpoint approval proofs.
    pub mcp_approval_key: Option<Vec<u8>>,
    /// Maximum JSON request body size for non-streaming routes.
    pub max_body_bytes: usize,
}

impl ApiConfig {
    /// Construct an [`ApiConfig`] with strict defaults and an explicit bearer token.
    #[must_use]
    pub fn new(port: u16, token: impl Into<String>) -> Self {
        Self {
            port,
            token: token.into(),
            allow_dev_origin: false,
            mcp_approval_key: None,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// Construct an [`ApiConfig`] reading dev-origin and MCP approval overrides from environment.
    #[must_use]
    pub fn with_env(port: u16, token: impl Into<String>) -> Self {
        Self {
            port,
            token: token.into(),
            allow_dev_origin: security::allow_dev_origin_from_env(),
            mcp_approval_key: security::mcp_approval_key_from_env(),
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self::new(DEFAULT_MANAGEMENT_PORT, "")
    }
}

/// Shared Axum router state owning [`ProxyRuntime`] and [`SharedProxyState`].
#[derive(Clone)]
pub struct ApiState {
    /// Immutable API server configuration.
    pub config: Arc<ApiConfig>,
    /// Live proxy runtime handle.
    pub proxy: ProxyRuntime,
    /// Shared core engine state lock.
    pub engine: SharedProxyState,
    /// Active session archive exports guarded against concurrent delete or duplicate export.
    pub archive_readers: Arc<Mutex<HashSet<String>>>,
    /// Async lock serializing `POST /api/sessions/import`.
    pub import_lock: Arc<tokio::sync::Mutex<()>>,
    /// Device catalog and actions; `None` answers device routes with 503.
    pub devices: Option<Arc<DeviceHub>>,
}

impl ApiState {
    /// Create shared [`ApiState`] wired to `proxy` and `config`.
    #[must_use]
    pub fn new(proxy: ProxyRuntime, config: ApiConfig) -> Self {
        if config.mcp_approval_key.is_some() {
            proxy.set_mcp_approval_key(config.mcp_approval_key.clone());
        }
        let engine = Arc::clone(proxy.state());
        Self {
            config: Arc::new(config),
            proxy,
            engine,
            archive_readers: Arc::new(Mutex::new(HashSet::new())),
            import_lock: Arc::new(tokio::sync::Mutex::new(())),
            devices: None,
        }
    }

    /// Serve `/api/devices` from `hub`.
    #[must_use]
    pub fn with_devices(mut self, hub: Arc<DeviceHub>) -> Self {
        self.devices = Some(hub);
        self
    }
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        version: streamglass_core::core_version(),
    })
}

/// Construct the minimal health router used by Gate 0 bootstrap.
#[must_use]
pub fn router() -> Router {
    Router::new().route("/api/health", routing::get(health))
}

/// Build the full authenticated Streamglass management API + WebSocket router.
#[must_use]
pub fn build_router(state: ApiState) -> Router {
    let max_body = state.config.max_body_bytes;

    let import_route = Router::new()
        .route(
            "/api/sessions/import",
            routing::post(routes_sessions::import_session),
        )
        .layer(DefaultBodyLimit::disable());

    Router::new()
        .route("/api/health", routing::get(health))
        // State, pending gates, settings, wake, lifecycle, LAN, CA
        .route("/api/state", routing::get(routes_state::get_state))
        .route("/api/pending", routing::get(routes_state::get_pending))
        .route(
            "/api/pending/{token}/approval",
            routing::post(routes_state::pending_approval),
        )
        .route(
            "/api/pending/{token}/resolve",
            routing::post(routes_state::resolve_pending),
        )
        .route(
            "/api/pending/{token}",
            routing::post(routes_state::resolve_pending),
        )
        .route("/api/wake", routing::post(routes_state::wake))
        .route(
            "/api/settings",
            routing::get(routes_state::get_settings).put(routes_state::put_settings),
        )
        .route("/api/proxy/start", routing::post(routes_state::proxy_start))
        .route("/api/proxy/stop", routing::post(routes_state::proxy_stop))
        .route(
            "/api/capture/pause",
            routing::post(routes_state::capture_pause),
        )
        .route(
            "/api/capture/resume",
            routing::post(routes_state::capture_resume),
        )
        .route("/api/lan", routing::get(routes_state::get_lan))
        .route(
            "/api/lan-devices",
            routing::post(routes_state::post_lan_devices),
        )
        .route(
            "/api/lan-devices/{address}",
            routing::delete(routes_state::delete_lan_device),
        )
        .route(
            "/api/certificate",
            routing::get(routes_state::get_certificate),
        )
        // Records, fields, events, body, analysis, pin, annotation/note, delete, search, export
        .route(
            "/api/records/{id}",
            routing::get(routes_records::get_record).delete(routes_records::delete_records),
        )
        .route(
            "/api/records",
            routing::delete(routes_records::delete_records),
        )
        .route(
            "/api/records/{id}/fields",
            routing::get(routes_records::get_record_fields),
        )
        .route(
            "/api/records/{id}/events",
            routing::get(routes_records::get_record_events),
        )
        .route(
            "/api/records/{id}/body",
            routing::get(routes_records::get_record_body),
        )
        .route(
            "/api/records/{id}/analysis",
            routing::get(routes_records::get_record_analysis),
        )
        .route(
            "/api/records/{id}/pin",
            routing::post(routes_records::pin_record),
        )
        .route(
            "/api/records/{id}/annotation",
            routing::patch(routes_records::patch_annotation),
        )
        .route(
            "/api/records/{id}/note",
            routing::put(routes_records::put_note),
        )
        .route(
            "/api/export/{id}",
            routing::get(routes_records::export_record),
        )
        .route("/api/export-all", routing::get(routes_records::export_all))
        .route(
            "/api/search",
            routing::get(routes_records::get_search).post(routes_records::post_search),
        )
        // Rules, folders, workspace config
        .route(
            "/api/rules",
            routing::get(routes_rules::get_rules).put(routes_rules::put_rules),
        )
        .route(
            "/api/rules/import",
            routing::post(routes_rules::import_rules),
        )
        .route("/api/folders", routing::post(routes_rules::create_folder))
        .route(
            "/api/folders/{id}",
            routing::patch(routes_rules::patch_folder).delete(routes_rules::delete_folder),
        )
        .route(
            "/api/workspace-config",
            routing::get(routes_rules::get_workspace_config)
                .put(routes_rules::put_workspace_config),
        )
        .route(
            "/api/workspaces/apply",
            routing::post(routes_rules::put_workspace_config),
        )
        // Traffic tools, scenarios, fixtures, replay, codecs, productivity
        .route(
            "/api/traffic-tools",
            routing::get(routes_tools::get_traffic_tools).put(routes_tools::put_traffic_tools),
        )
        .route(
            "/api/scenarios",
            routing::get(routes_tools::get_scenarios).put(routes_tools::put_scenarios),
        )
        .route(
            "/api/records/{id}/fixture",
            routing::post(routes_tools::create_fixture),
        )
        .route("/api/replay", routing::post(routes_tools::replay_single))
        .route(
            "/api/replay-jobs",
            routing::get(routes_tools::list_replay_jobs).post(routes_tools::start_replay_job),
        )
        .route(
            "/api/replay-jobs/{job}",
            routing::get(routes_tools::get_replay_job).delete(routes_tools::cancel_replay_job),
        )
        .route(
            "/api/replay-jobs/{job}/cancel",
            routing::post(routes_tools::cancel_replay_job),
        )
        .route(
            "/api/codecs",
            routing::get(routes_tools::get_codecs).put(routes_tools::put_codecs),
        )
        .route(
            "/api/codecs/{id}/key",
            routing::post(routes_tools::set_codec_key),
        )
        .route(
            "/api/records/{id}/decode",
            routing::post(routes_tools::decode_record),
        )
        .route(
            "/api/pending/{token}/decode",
            routing::post(routes_tools::decode_pending),
        )
        .route(
            "/api/productivity",
            routing::get(routes_tools::get_productivity).put(routes_tools::put_productivity),
        )
        .route("/api/analysis", routing::get(routes_tools::get_analysis))
        .route("/api/journeys", routing::get(routes_tools::get_journeys))
        // Capture sessions (archives)
        .route(
            "/api/sessions",
            routing::get(routes_sessions::list_sessions).post(routes_sessions::create_session),
        )
        .merge(import_route)
        .route(
            "/api/sessions/{session}",
            routing::get(routes_sessions::get_session)
                .patch(routes_sessions::rename_session)
                .delete(routes_sessions::delete_session),
        )
        .route(
            "/api/sessions/{session}/export",
            routing::get(routes_sessions::export_session),
        )
        .route(
            "/api/sessions/{session}/records/{record}",
            routing::get(routes_sessions::get_session_record),
        )
        // Devices
        .route("/api/devices", routing::get(routes_devices::list_devices))
        .route(
            "/api/devices/activity",
            routing::get(routes_devices::list_activity),
        )
        .route(
            "/api/devices/{device}/logs",
            routing::get(routes_devices::read_logs),
        )
        .route(
            "/api/devices/{device}/views",
            routing::get(routes_devices::view_tree),
        )
        .route(
            "/api/devices/{device}/frame",
            routing::get(routes_devices::mirror_frame),
        )
        .route(
            "/api/devices/{device}/apps/{bundle}/files",
            routing::get(routes_devices::list_files),
        )
        .route(
            "/api/devices/{device}/apps/{bundle}/file",
            routing::get(routes_devices::read_file),
        )
        .route(
            "/api/devices/{device}/apps",
            routing::get(routes_devices::list_apps),
        )
        .route(
            "/api/devices/{device}/media",
            routing::get(routes_devices::list_media),
        )
        .route(
            "/api/devices/{device}/actions",
            routing::post(routes_devices::perform_action),
        )
        // WebSocket
        .route("/api/ws", routing::get(ws::ws_handler))
        .fallback(|| async { ApiError::not_found("Not Found") })
        .method_not_allowed_fallback(|| async {
            ApiError::method_not_allowed("Method Not Allowed")
        })
        .layer(DefaultBodyLimit::max(max_body))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::boundary_middleware,
        ))
        .with_state(state)
}

/// Serve the management API on an already-bound [`TcpListener`].
pub async fn serve_listener(listener: TcpListener, state: ApiState) -> anyhow::Result<()> {
    let app = build_router(state);
    axum::serve(listener, app).await?;
    Ok(())
}

/// Bind `addr` and serve the Streamglass management HTTP/WebSocket API.
pub async fn serve(addr: SocketAddr, state: ApiState) -> anyhow::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    serve_listener(listener, state).await
}
