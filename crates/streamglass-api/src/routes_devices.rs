//! Device catalog and typed device actions (`/api/devices`).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde_json::Map;
use streamglass_platform::PlatformError;
use streamglass_platform::device_control::{
    ActionOutcome, DeviceAction, DeviceApp, DeviceCatalog, DeviceHub, DeviceMedia, error_message,
};

use crate::ApiState;
use crate::error::{ApiError, ApiJson};

const DEFAULT_MEDIA_LIMIT: usize = 50;
const MAX_MEDIA_LIMIT: usize = 500;

fn hub(state: &ApiState) -> Result<&DeviceHub, ApiError> {
    state.devices.as_deref().ok_or_else(|| ApiError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        code: "devices_unavailable".to_string(),
        message: "Device control is not available".to_string(),
        extra: Map::new(),
    })
}

fn platform_error(err: PlatformError) -> ApiError {
    match err {
        PlatformError::InvalidInput(message) => ApiError::invalid_request(message),
        PlatformError::Unsupported(message) => ApiError::conflict("unsupported", message),
        other => ApiError {
            status: StatusCode::BAD_GATEWAY,
            code: "device_error".to_string(),
            message: error_message(&other),
            extra: Map::new(),
        },
    }
}

/// `GET /api/devices`
pub async fn list_devices(State(state): State<ApiState>) -> Result<Json<DeviceCatalog>, ApiError> {
    Ok(Json(hub(&state)?.catalog().await))
}

/// `GET /api/devices/{device}/apps`
pub async fn list_apps(
    State(state): State<ApiState>,
    Path(device): Path<String>,
) -> Result<Json<Vec<DeviceApp>>, ApiError> {
    hub(&state)?
        .apps(&device)
        .await
        .map(Json)
        .map_err(platform_error)
}

/// `GET /api/devices/{device}/media?limit=N`
pub async fn list_media(
    State(state): State<ApiState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Vec<DeviceMedia>>, ApiError> {
    let limit = match query.get("limit") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| ApiError::invalid_request("limit must be a number"))?
            .clamp(1, MAX_MEDIA_LIMIT),
        None => DEFAULT_MEDIA_LIMIT,
    };
    hub(&state)?
        .media(Some(&device), limit)
        .map(Json)
        .map_err(platform_error)
}

/// `POST /api/devices/{device}/actions` with a typed action body, e.g. `{"type":"screenshot"}`.
pub async fn perform_action(
    State(state): State<ApiState>,
    Path(device): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<ActionOutcome>, ApiError> {
    let action: DeviceAction = serde_json::from_value::<DeviceAction>(body)
        .map_err(|e| ApiError::invalid_request(format!("Invalid device action: {e}")))?;
    hub(&state)?
        .perform(&device, &action)
        .await
        .map(Json)
        .map_err(platform_error)
}
