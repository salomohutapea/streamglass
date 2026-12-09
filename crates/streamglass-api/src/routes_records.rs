//! Capture record inspection, fields, pins, annotations, deletion, search, and exports.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Mutex;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::stream;
use serde_json::{Value, json};
use streamglass_core::{
    CaptureAnnotation, CaptureRecord, CoreError, CustomFieldEngine, CustomFieldScriptRequest,
    CustomFieldScriptRunner, SearchCondition, SearchMode, SearchScope, storage,
};

use crate::ApiState;
use crate::error::{self, ApiError, ApiJson};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FieldScriptCacheKey {
    source: String,
    name: String,
    url: String,
    method: String,
    values: Vec<String>,
}

impl FieldScriptCacheKey {
    fn from_request(request: &CustomFieldScriptRequest) -> Self {
        Self {
            source: request.source.clone(),
            name: request.context_name(),
            url: request.url.clone(),
            method: request.method.clone(),
            values: request.values.clone(),
        }
    }
}

trait CustomFieldScriptRequestExt {
    fn context_name(&self) -> String;
}

impl CustomFieldScriptRequestExt for CustomFieldScriptRequest {
    fn context_name(&self) -> String {
        self.name.clone()
    }
}

struct RecordingFieldRunner {
    inner: std::sync::Arc<dyn CustomFieldScriptRunner>,
    recorded: Mutex<HashMap<FieldScriptCacheKey, Result<Vec<Value>, String>>>,
}

impl RecordingFieldRunner {
    fn new(inner: std::sync::Arc<dyn CustomFieldScriptRunner>) -> Self {
        Self {
            inner,
            recorded: Mutex::new(HashMap::new()),
        }
    }

    fn into_recorded(self) -> HashMap<FieldScriptCacheKey, Result<Vec<Value>, String>> {
        self.recorded
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl CustomFieldScriptRunner for RecordingFieldRunner {
    fn evaluate_custom_field(
        &self,
        request: CustomFieldScriptRequest,
    ) -> Result<Vec<Value>, CoreError> {
        let key = FieldScriptCacheKey::from_request(&request);
        let result = self.inner.evaluate_custom_field(request);
        let stored = match &result {
            Ok(values) => Ok(values.clone()),
            Err(err) => Err(err.to_string()),
        };
        if let Ok(mut guard) = self.recorded.lock() {
            guard.insert(key, stored);
        }
        result
    }
}

struct ReplayFieldRunner {
    recorded: HashMap<FieldScriptCacheKey, Result<Vec<Value>, String>>,
}

impl CustomFieldScriptRunner for ReplayFieldRunner {
    fn evaluate_custom_field(
        &self,
        request: CustomFieldScriptRequest,
    ) -> Result<Vec<Value>, CoreError> {
        let key = FieldScriptCacheKey::from_request(&request);
        match self.recorded.get(&key) {
            Some(Ok(values)) => Ok(values.clone()),
            Some(Err(message)) => Err(CoreError::Validation(message.clone())),
            None => Err(CoreError::Validation(
                "Custom field script snapshot expired".to_string(),
            )),
        }
    }
}

enum RawBodyPayload {
    Base64(String),
    Utf8(Vec<u8>),
    SpillFile {
        bodies_dir: std::path::PathBuf,
        rel: String,
    },
}

fn parse_after_event(query: &HashMap<String, String>) -> Result<Option<isize>, ApiError> {
    match query.get("afterEvent") {
        None => Ok(None),
        Some(raw) => {
            let parsed: isize = raw
                .parse()
                .map_err(|_| ApiError::invalid_request("afterEvent must be an integer"))?;
            Ok(Some(parsed))
        }
    }
}

/// `GET /api/records/{id}` (`?compact=1&afterEvent=N`, `backend/api.py:64-78`).
pub async fn get_record(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let compact = query.get("compact").map(String::as_str) == Some("1");
    let after_event = parse_after_event(&query)?;
    let guard = state.engine.lock();
    let detail = guard.get_record_detail(&id, compact, after_event)?;
    Ok(Json(detail))
}

/// `GET /api/records/{id}/fields` (`backend/api.py:290-296`).
pub async fn get_record_fields(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (record, rev, fields_config) = {
        let mut guard = state.engine.lock();
        let has_scripts = guard.productivity.fields.iter().any(|field| {
            field
                .script
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        });
        if !has_scripts {
            let res = guard.evaluate_record_fields(&id, None, true)?;
            return Ok(Json(res));
        }
        let Some(record) = guard.records.get(&id).cloned() else {
            return Err(ApiError::not_found("Not Found"));
        };
        let rev = guard.record_revs.get(&id).copied().unwrap_or(0);
        let fields_config = guard.productivity.fields.clone();
        let preview = guard
            .field_engine
            .evaluate(&record, rev, &fields_config, true);
        if !preview.iter().any(|entry| entry.state == "pending") {
            let res = guard.evaluate_record_fields(&id, None, true)?;
            return Ok(Json(res));
        }
        (record, rev, fields_config)
    };

    let runner = RecordingFieldRunner::new(state.proxy.custom_field_runner());
    let record_for_task = record;
    let fields_for_task = fields_config.clone();
    let (full_display, runner) = tokio::task::spawn_blocking(move || {
        let mut local_engine = CustomFieldEngine::new();
        let (display, _) =
            local_engine.evaluate_full(&record_for_task, rev, &fields_for_task, Some(&runner));
        (display, runner)
    })
    .await
    .map_err(|err| {
        ApiError::from(CoreError::Internal(format!(
            "Custom field evaluation failed: {err}"
        )))
    })?;

    let replay_runner = ReplayFieldRunner {
        recorded: runner.into_recorded(),
    };
    let mut guard = state.engine.lock();
    if !guard.records.contains_key(&id) {
        return Err(ApiError::not_found("Not Found"));
    }
    let current_rev = guard.record_revs.get(&id).copied().unwrap_or(0);
    if current_rev == rev && guard.productivity.fields == fields_config {
        let res = guard.evaluate_record_fields(&id, Some(&replay_runner), true)?;
        Ok(Json(res))
    } else {
        Ok(Json(json!({
            "id": id,
            "rev": rev,
            "fields": full_display,
        })))
    }
}

/// `GET /api/records/{id}/events` (`?compact=1&afterEvent=N`).
pub async fn get_record_events(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let compact = query.get("compact").map(String::as_str) == Some("1");
    let after_event = parse_after_event(&query)?;
    let guard = state.engine.lock();
    let detail = guard.get_record_detail(&id, compact, Some(after_event.unwrap_or(0)))?;
    Ok(Json(json!({
        "id": id,
        "events": detail.get("events").cloned().unwrap_or_else(|| json!([])),
        "eventsFrom": detail.get("eventsFrom").cloned().unwrap_or_else(|| json!(0)),
    })))
}

/// `GET /api/records/{id}/body` (`?stage=request|response`).
pub async fn get_record_body(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    use base64::Engine as _;

    let stage = query.get("stage").map(String::as_str).unwrap_or("response");
    if stage != "request" && stage != "response" {
        return Err(ApiError::invalid_request(
            "stage must be request or response",
        ));
    }

    let (payload, content_type) = {
        let guard = state.engine.lock();
        let record = guard
            .records
            .get(&id)
            .ok_or_else(|| ApiError::not_found("Not Found"))?;
        if record.kind == "tunnel" {
            return Err(ApiError::invalid_request(
                "SSL inspection is required to export HTTP contents from an encrypted tunnel",
            ));
        }
        let message = if stage == "request" {
            record.request.as_ref()
        } else {
            record.response.as_ref()
        }
        .ok_or_else(|| ApiError::not_found("Not Found"))?;

        if message.body_unavailable == Some(true) {
            return Err(ApiError::invalid_request(
                "Full body export is unavailable because this message was streamed without \
                 retaining its body.",
            ));
        }

        let payload = if let Some(rel) = message.body_file.as_deref().filter(|s| !s.is_empty()) {
            RawBodyPayload::SpillFile {
                bodies_dir: guard.bodies_dir().to_path_buf(),
                rel: rel.to_string(),
            }
        } else if !message.body_base64.is_empty() {
            RawBodyPayload::Base64(message.body_base64.clone())
        } else {
            RawBodyPayload::Utf8(message.body.as_bytes().to_vec())
        };
        let content_type = message
            .header("content-type")
            .unwrap_or("application/octet-stream")
            .to_string();
        (payload, content_type)
    };

    let bytes = match payload {
        RawBodyPayload::Base64(encoded) => base64::engine::general_purpose::STANDARD
            .decode(&encoded)
            .map_err(|_| ApiError::invalid_request("Invalid base64 body"))?,
        RawBodyPayload::Utf8(raw) => raw,
        RawBodyPayload::SpillFile { bodies_dir, rel } => tokio::task::spawn_blocking(move || {
            streamglass_core::load_raw_body_from_file(&bodies_dir, &rel)
        })
        .await
        .map_err(|err| ApiError::from(CoreError::Internal(format!("Read body failed: {err}"))))??
        .to_vec(),
    };

    Ok((StatusCode::OK, [(CONTENT_TYPE, content_type)], bytes).into_response())
}

/// `GET /api/records/{id}/analysis`
pub async fn get_record_analysis(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let mut guard = state.engine.lock();
    let analysis = guard.analyze_record(&id, None)?;
    Ok(Json(
        serde_json::to_value(analysis).map_err(CoreError::from)?,
    ))
}

/// `POST /api/records/{id}/pin` (`backend/api.py:102-111`).
pub async fn pin_record(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    if !state.engine.lock().records.contains_key(&id) {
        return Err(ApiError::not_found("Not Found"));
    }
    let map = error::expect_object(body, "Expected pinned boolean")?;
    if map.len() != 1 || !map.contains_key("pinned") {
        return Err(ApiError::invalid_request("Expected pinned boolean"));
    }
    let pinned = map
        .get("pinned")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::invalid_request("Expected pinned boolean"))?;

    let mut guard = state.engine.lock();
    let saved_pinned = guard.set_pin(&id, pinned)?;
    Ok(Json(json!({ "id": id, "pinned": saved_pinned })))
}

/// `PATCH /api/records/{id}/annotation` (`backend/productivity.py:399-414`).
pub async fn patch_annotation(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected note and a supported highlight color")?;
    if map.len() != 2 || !map.contains_key("note") || !map.contains_key("color") {
        return Err(ApiError::invalid_request(
            "Expected note and a supported highlight color",
        ));
    }
    let note = map
        .get("note")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_request("Invalid note"))?
        .to_string();
    let color = map
        .get("color")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_request("Expected note and a supported highlight color"))?
        .to_string();

    let mut guard = state.engine.lock();
    let checked = guard.annotate_record(&id, CaptureAnnotation { note, color })?;
    Ok(Json(
        serde_json::to_value(checked).map_err(CoreError::from)?,
    ))
}

/// `PUT /api/records/{id}/note` — convenience note/annotation update.
pub async fn put_note(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected note")?;
    for key in map.keys() {
        if key != "note" && key != "color" {
            return Err(ApiError::invalid_request(
                "Expected note and optional highlight color",
            ));
        }
    }
    let note = map
        .get("note")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_request("Invalid note"))?
        .to_string();

    let mut guard = state.engine.lock();
    let existing_color = guard
        .records
        .get(&id)
        .and_then(|r| r.annotation.as_ref().map(|a| a.color.clone()))
        .unwrap_or_default();
    let color = match map.get("color") {
        None => existing_color,
        Some(v) => v
            .as_str()
            .ok_or_else(|| {
                ApiError::invalid_request("Expected note and a supported highlight color")
            })?
            .to_string(),
    };
    let checked = guard.annotate_record(&id, CaptureAnnotation { note, color })?;
    Ok(Json(
        serde_json::to_value(checked).map_err(CoreError::from)?,
    ))
}

/// `DELETE /api/records` and `DELETE /api/records/{id}` (`backend/api.py:483-490`).
pub async fn delete_records(
    State(state): State<ApiState>,
    id: Option<Path<String>>,
    Query(query): Query<HashMap<String, String>>,
    req: Request,
) -> Result<Json<Value>, ApiError> {
    let target_id = id.map(|Path(s)| s);
    let device = query
        .get("device")
        .map(String::as_str)
        .filter(|s| !s.is_empty());
    let unpinned_only = matches!(
        query.get("unpinned").map(String::as_str),
        Some("1") | Some("true")
    );

    let body_bytes = axum::body::to_bytes(req.into_body(), state.config.max_body_bytes)
        .await
        .map_err(|e| ApiError::invalid_request(e.to_string()))?;

    let bulk_ids: Option<Vec<String>> = if !body_bytes.is_empty() {
        let val: Value = serde_json::from_slice(&body_bytes)
            .map_err(|e| ApiError::invalid_request(e.to_string()))?;
        let map = error::expect_object(val, "Expected ids array")?;
        if map.len() != 1 || !map.contains_key("ids") {
            return Err(ApiError::invalid_request("Expected ids array"));
        }
        let arr = map
            .get("ids")
            .and_then(Value::as_array)
            .ok_or_else(|| ApiError::invalid_request("Expected ids array"))?;
        let mut ids = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| ApiError::invalid_request("Expected string record ids"))?;
            ids.push(s.to_string());
        }
        Some(ids)
    } else {
        None
    };

    let deleted = {
        let mut guard = state.engine.lock();
        if unpinned_only && target_id.is_none() && device.is_none() && bulk_ids.is_none() {
            guard.clear_unpinned_captures()?
        } else if let Some(ids) = bulk_ids {
            let mut count = 0usize;
            for record_id in ids {
                count += guard.delete_records(Some(&record_id), device)?;
            }
            count
        } else {
            guard.delete_records(target_id.as_deref(), device)?
        }
    };

    Ok(Json(json!({ "deleted": deleted })))
}

/// `GET /api/search` (`backend/api.py:113-114`).
pub async fn get_search(
    State(state): State<ApiState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let scope = query.get("scope").map(String::as_str).unwrap_or("url");
    let q = query.get("q").map(String::as_str).unwrap_or("");
    let mode = query.get("mode").map(String::as_str).unwrap_or("contains");

    let mut guard = state.engine.lock();
    let res = guard.search(scope, q, mode)?;
    Ok(Json(serde_json::to_value(res).map_err(CoreError::from)?))
}

/// `POST /api/search` — single or compound AND/OR search via `EngineState::search_with_scope`.
pub async fn post_search(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected search payload")?;
    let scope_str = map.get("scope").and_then(Value::as_str).unwrap_or("url");
    let q = map
        .get("q")
        .or_else(|| map.get("query"))
        .or_else(|| map.get("filter"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mode_str = map
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("contains");
    let conditions: Vec<SearchCondition> = match map.get("conditions") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| {
            ApiError::invalid_request(format!("Invalid extra search condition: {e}"))
        })?,
    };

    let mut guard = state.engine.lock();
    let res =
        if conditions.is_empty() && matches!(scope_str, "url" | "request" | "response" | "event") {
            guard.search(scope_str, q, mode_str)?
        } else {
            let scope = SearchScope::parse(scope_str)?;
            let mode = SearchMode::parse(mode_str)?;
            guard.search_with_scope(scope, q, mode, &conditions)?
        };
    Ok(Json(serde_json::to_value(res).map_err(CoreError::from)?))
}

/// `GET /api/export/{id}` (`backend/api.py:536-640`).
pub async fn export_record(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let (item, include_metadata, bodies_dir) = {
        let guard = state.engine.lock();
        let item = guard
            .records
            .get(&id)
            .cloned()
            .ok_or_else(|| ApiError::not_found("Not Found"))?;
        (
            item,
            guard.settings.export_include_metadata,
            guard.bodies_dir().to_path_buf(),
        )
    };

    let fmt = query
        .get("format")
        .map(String::as_str)
        .unwrap_or("request")
        .to_string();
    let exported = tokio::task::spawn_blocking(move || {
        streamglass_core::export_record_data_with_bodies(
            &item,
            &fmt,
            include_metadata,
            Some(&bodies_dir),
        )
    })
    .await
    .map_err(|err| ApiError::from(CoreError::Internal(format!("Export failed: {err}"))))??;
    let disp = format!("attachment; filename=\"{}\"", exported.filename);
    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, exported.content_type.to_string()),
            (CONTENT_DISPOSITION, disp),
        ],
        exported.text,
    )
        .into_response())
}

/// `GET /api/export-all` — streamed v1 JSON export (`backend/api.py:523-542`).
pub async fn export_all(State(state): State<ApiState>) -> Result<Response, ApiError> {
    // Snapshot under the lock, then serialize without it so a large export never stalls the proxy.
    let (records, bodies_dir): (Vec<CaptureRecord>, std::path::PathBuf) = {
        let guard = state.engine.lock();
        (
            guard.records.values().cloned().collect(),
            guard.bodies_dir().to_path_buf(),
        )
    };
    let buf = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, CoreError> {
        let refs: Vec<&CaptureRecord> = records.iter().collect();
        let mut buf = Vec::new();
        storage::write_export_all_v1_json_with_bodies(&refs, Some(&bodies_dir), &mut buf)?;
        Ok(buf)
    })
    .await
    .map_err(|err| ApiError::from(CoreError::Internal(format!("Export failed: {err}"))))??;

    let bytes = Bytes::from(buf);
    let chunks: Vec<Result<Bytes, Infallible>> = (0..bytes.len())
        .step_by(64 * 1024)
        .map(|start| Ok(bytes.slice(start..(start + 64 * 1024).min(bytes.len()))))
        .collect();
    let body = Body::from_stream(stream::iter(chunks));

    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/json; charset=utf-8"),
            (
                CONTENT_DISPOSITION,
                "attachment; filename=\"streamglass-session.json\"",
            ),
        ],
        body,
    )
        .into_response())
}
