//! Device catalog and typed device actions (`/api/devices`).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Map;
use streamglass_platform::PlatformError;
use streamglass_platform::device_control::{
    ActionOutcome, ActivityEntry, DeviceAction, DeviceApp, DeviceCatalog, DeviceHub, DeviceMedia,
    FileContents, FileEntry, LogBatch, LogQuery, StoragePath, ViewTree, error_message,
};

use crate::ApiState;
use crate::error::{ApiError, ApiJson};

const DEFAULT_MEDIA_LIMIT: usize = 50;
const MAX_MEDIA_LIMIT: usize = 500;
const DEFAULT_ACTIVITY_LIMIT: usize = 100;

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
        PlatformError::StorageLimit(message) => ApiError {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: "too_large".to_string(),
            message,
            extra: Map::new(),
        },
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

fn limit_param(
    query: &HashMap<String, String>,
    default: usize,
    max: usize,
) -> Result<usize, ApiError> {
    match query.get("limit") {
        Some(raw) => Ok(raw
            .parse::<usize>()
            .map_err(|_| ApiError::invalid_request("limit must be a number"))?
            .clamp(1, max)),
        None => Ok(default),
    }
}

/// `GET /api/devices/{device}/media?limit=N`
pub async fn list_media(
    State(state): State<ApiState>,
    Path(device): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Vec<DeviceMedia>>, ApiError> {
    let limit = limit_param(&query, DEFAULT_MEDIA_LIMIT, MAX_MEDIA_LIMIT)?;
    hub(&state)?
        .media(Some(&device), limit)
        .map(Json)
        .map_err(platform_error)
}

/// `GET /api/devices/activity?device=ID&limit=N`, newest first.
pub async fn list_activity(
    State(state): State<ApiState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Vec<ActivityEntry>>, ApiError> {
    let limit = limit_param(&query, DEFAULT_ACTIVITY_LIMIT, MAX_MEDIA_LIMIT)?;
    hub(&state)?
        .activity(query.get("device").map(String::as_str), limit)
        .map(Json)
        .map_err(platform_error)
}

/// `GET /api/devices/{device}/logs?after=SEQ&limit=N&minLevel=warning&bundleId=ID&text=T`
pub async fn read_logs(
    State(state): State<ApiState>,
    Path(device): Path<String>,
    Query(query): Query<LogQuery>,
) -> Result<Json<LogBatch>, ApiError> {
    hub(&state)?
        .logs(&device, &query)
        .await
        .map(Json)
        .map_err(platform_error)
}

#[derive(Debug, Deserialize)]
pub struct FileQuery {
    #[serde(default)]
    path: String,
}

fn storage_path(query: &FileQuery) -> Result<StoragePath, ApiError> {
    StoragePath::parse(&query.path).map_err(platform_error)
}

/// `GET /api/devices/{device}/apps/{bundle}/files?path=Library/Preferences`
pub async fn list_files(
    State(state): State<ApiState>,
    Path((device, bundle)): Path<(String, String)>,
    Query(query): Query<FileQuery>,
) -> Result<Json<Vec<FileEntry>>, ApiError> {
    let path = storage_path(&query)?;
    hub(&state)?
        .list_files(&device, &bundle, &path)
        .await
        .map(Json)
        .map_err(platform_error)
}

/// `GET /api/devices/{device}/apps/{bundle}/file?path=Documents/app.db`, as a typed preview.
pub async fn read_file(
    State(state): State<ApiState>,
    Path((device, bundle)): Path<(String, String)>,
    Query(query): Query<FileQuery>,
) -> Result<Json<FileContents>, ApiError> {
    let path = storage_path(&query)?;
    hub(&state)?
        .read_file(&device, &bundle, &path)
        .await
        .map(Json)
        .map_err(platform_error)
}

/// `GET /api/devices/{device}/views`
pub async fn view_tree(
    State(state): State<ApiState>,
    Path(device): Path<String>,
) -> Result<Json<ViewTree>, ApiError> {
    hub(&state)?
        .view_tree(&device)
        .await
        .map(Json)
        .map_err(platform_error)
}

/// `GET /api/devices/{device}/frame`: the screen right now as a PNG.
pub async fn mirror_frame(
    State(state): State<ApiState>,
    Path(device): Path<String>,
) -> Result<Response, ApiError> {
    let path = hub(&state)?
        .mirror_frame(&device)
        .await
        .map_err(platform_error)?;
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|e| platform_error(e.into()))?;
    Ok(([(header::CONTENT_TYPE, "image/png")], bytes).into_response())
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
