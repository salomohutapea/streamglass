//! Traffic tools, scenarios, fixtures, replay/repeat jobs, codecs, productivity, analysis,
//! and journeys routes.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use serde_json::{Value, json};
use streamglass_core::codecs;
use streamglass_core::productivity;
use streamglass_core::{
    CodecProfile, CoreError, HttpMessage, ProductivityConfig, RevisionConflict,
};
use streamglass_proxy::{ReplayJob, ReplayRequestInput, StartRepeatJobRequest};

use crate::ApiState;
use crate::error::{self, ApiError, ApiJson};
use crate::routes_rules;

/// `GET /api/traffic-tools` (`backend/api.py:88-100`).
pub async fn get_traffic_tools(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    Ok(Json(json!({
        "config": guard.traffic_tools,
        "revision": guard.traffic_tools_revision,
    })))
}

/// `PUT /api/traffic-tools` (`backend/api.py:88-100`).
pub async fn put_traffic_tools(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let mut map = error::expect_object(
        body,
        "Expected traffic tools config and a nonnegative integer revision",
    )?;
    if !map.contains_key("revision") {
        return Err(ApiError::revision_required(
            "Read /api/traffic-tools and include its revision when saving traffic tools.",
        ));
    }
    if map.len() != 2 || !map.contains_key("config") {
        return Err(ApiError::invalid_request(
            "Expected traffic tools config and a nonnegative integer revision",
        ));
    }
    let rev = map.get("revision").and_then(Value::as_u64).ok_or_else(|| {
        ApiError::invalid_request(
            "Expected traffic tools config and a nonnegative integer revision",
        )
    })?;
    {
        let guard = state.engine.lock();
        if rev != guard.traffic_tools_revision {
            return Err(ApiError::from(CoreError::RevisionConflict(
                RevisionConflict {
                    code: "revision_conflict".to_string(),
                    message: "Traffic tools changed in another window or MCP client. \
                              Reload before saving."
                        .to_string(),
                    conflict_key: Some("trafficToolsRevision".to_string()),
                    current_revision: Some(guard.traffic_tools_revision),
                },
            )));
        }
    }
    let Some(cfg_val) = map.remove("config") else {
        return Err(ApiError::invalid_request(
            "Expected traffic tools config and a nonnegative integer revision",
        ));
    };
    let cfg = routes_rules::parse_traffic_tools_value(cfg_val)?;

    let mut guard = state.engine.lock();
    let (saved, new_rev) = guard.put_traffic_tools(Some(rev), cfg)?;
    Ok(Json(json!({ "config": saved, "revision": new_rev })))
}

/// `GET /api/scenarios` (`backend/lab.py:143-148`).
pub async fn get_scenarios(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    Ok(Json(json!({ "rules": guard.scenarios })))
}

/// `PUT /api/scenarios` (`backend/lab.py:143-148`).
pub async fn put_scenarios(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected at most 100 scenario rules")?;
    let Some(rules_val) = map.get("rules").filter(|_| map.len() == 1) else {
        return Err(ApiError::invalid_request(
            "Expected at most 100 scenario rules",
        ));
    };
    let rules = routes_rules::parse_scenarios_rules(rules_val)?;

    let mut guard = state.engine.lock();
    guard.put_scenarios(rules)?;
    Ok(Json(json!({ "rules": guard.scenarios })))
}

/// `POST /api/records/{id}/fixture` (`backend/lab.py:150-160`).
pub async fn create_fixture(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !state.engine.lock().records.contains_key(&id) {
        return Err(ApiError::not_found("Not Found"));
    }
    let map = error::expect_object(body, "Expected fixture name and optional timedSse boolean")?;
    for key in map.keys() {
        if key != "name" && key != "timedSse" {
            return Err(ApiError::invalid_request(
                "Expected fixture name and optional timedSse boolean",
            ));
        }
    }
    let name = match map.get("name") {
        None => None,
        Some(v) => Some(v.as_str().ok_or_else(|| {
            ApiError::invalid_request("Fixture name must contain 1..256 characters")
        })?),
    };
    let timed_sse = match map.get("timedSse") {
        None => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            ApiError::invalid_request("Expected fixture name and optional timedSse boolean")
        })?,
    };

    let rule = {
        let mut guard = state.engine.lock();
        let rule = guard.build_fixture_from_record(&id, name, timed_sse)?;
        let mut next_tools = guard.traffic_tools.clone();
        next_tools.map_local_rules.push(rule.clone());
        let rev = guard.traffic_tools_revision;
        guard.put_traffic_tools(Some(rev), next_tools)?;
        rule
    };

    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(rule).map_err(CoreError::from)?),
    ))
}

fn parse_replay_input(val: &Value) -> Result<ReplayRequestInput, ApiError> {
    let map = val.as_object().ok_or_else(|| {
        ApiError::invalid_request("Send requires explicit url, method, headers, and bodyBase64")
    })?;
    if map.len() != 4
        || !map.contains_key("url")
        || !map.contains_key("method")
        || !map.contains_key("headers")
        || !map.contains_key("bodyBase64")
    {
        return Err(ApiError::invalid_request(
            "Send requires explicit url, method, headers, and bodyBase64",
        ));
    }
    serde_json::from_value(val.clone()).map_err(|_| {
        ApiError::invalid_request("Send requires explicit url, method, headers, and bodyBase64")
    })
}

/// `POST /api/replay` (`backend/lab.py:162-167`).
pub async fn replay_single(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !state.proxy.is_running() {
        return Err(ApiError::invalid_request(
            "Start the proxy before sending a request",
        ));
    }
    let input = parse_replay_input(&body)?;
    let id = state.proxy.replay_request(input)?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "id": id }))))
}

/// `GET /api/replay-jobs` (`backend/repeat_replay.py:116`).
pub async fn list_replay_jobs(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let jobs = state.proxy.list_repeat_jobs();
    Ok(Json(json!({ "jobs": jobs })))
}

/// `POST /api/replay-jobs` (`backend/repeat_replay.py:100-115`).
pub async fn start_replay_job(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<(StatusCode, Json<ReplayJob>), ApiError> {
    if !state.proxy.is_running() {
        return Err(ApiError::invalid_request(
            "Start the proxy before sending repeated requests",
        ));
    }
    let map = error::expect_object(
        body,
        "Expected request, count, intervalMs, timeoutMs, stopOnError, and confirmSend",
    )?;
    const REQUIRED: &[&str] = &[
        "request",
        "count",
        "intervalMs",
        "timeoutMs",
        "stopOnError",
        "confirmSend",
    ];
    if map.len() != REQUIRED.len() {
        return Err(ApiError::invalid_request(
            "Expected request, count, intervalMs, timeoutMs, stopOnError, and confirmSend",
        ));
    }

    let Some(request_val) = map.get("request") else {
        return Err(ApiError::invalid_request(
            "Expected request, count, intervalMs, timeoutMs, stopOnError, and confirmSend",
        ));
    };
    if !REQUIRED.iter().all(|key| map.contains_key(*key)) {
        return Err(ApiError::invalid_request(
            "Expected request, count, intervalMs, timeoutMs, stopOnError, and confirmSend",
        ));
    }
    let request = parse_replay_input(request_val)?;
    let count = map
        .get("count")
        .and_then(Value::as_u64)
        .ok_or_else(|| ApiError::invalid_request("count must be 1..100"))? as usize;
    let interval_ms = map
        .get("intervalMs")
        .and_then(Value::as_u64)
        .ok_or_else(|| ApiError::invalid_request("intervalMs must be 0..60000"))?;
    let timeout_ms = map
        .get("timeoutMs")
        .and_then(Value::as_u64)
        .ok_or_else(|| ApiError::invalid_request("timeoutMs must be 1000..60000"))?;
    let stop_on_error = map
        .get("stopOnError")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            ApiError::invalid_request("Repeated sending requires explicit confirmation")
        })?;
    let confirm_send = map
        .get("confirmSend")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            ApiError::invalid_request("Repeated sending requires explicit confirmation")
        })?;

    let job = state
        .proxy
        .start_repeat_job(StartRepeatJobRequest {
            request,
            count,
            interval_ms,
            timeout_ms,
            stop_on_error,
            confirm_send,
        })
        .map_err(|err| match err {
            CoreError::Conflict { message, .. } => ApiError::conflict_http(message),
            other => ApiError::from(other),
        })?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

/// `GET /api/replay-jobs/{job}`
pub async fn get_replay_job(
    State(state): State<ApiState>,
    Path(job_id): Path<String>,
) -> Result<Json<ReplayJob>, ApiError> {
    state
        .proxy
        .repeat_job_status(&job_id)
        .map(Json)
        .ok_or_else(|| ApiError::not_found("Not Found"))
}

/// `POST /api/replay-jobs/{job}/cancel` and `DELETE /api/replay-jobs/{job}`
/// (`backend/repeat_replay.py:118-127`).
pub async fn cancel_replay_job(
    State(state): State<ApiState>,
    Path(job_id): Path<String>,
) -> Result<Json<ReplayJob>, ApiError> {
    let job = state.proxy.cancel_repeat_job(&job_id).await?;
    Ok(Json(job))
}

/// `GET /api/codecs` (`backend/codecs.py:168-173`).
pub async fn get_codecs(
    State(state): State<ApiState>,
) -> Result<Json<Vec<CodecProfile>>, ApiError> {
    let guard = state.engine.lock();
    Ok(Json(guard.codecs.clone()))
}

/// `PUT /api/codecs` (`backend/codecs.py:168-173`).
pub async fn put_codecs(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Vec<CodecProfile>>, ApiError> {
    let profiles = routes_rules::parse_codecs_value(&body)?;

    let mut guard = state.engine.lock();
    guard.put_codecs(profiles)?;
    Ok(Json(guard.codecs.clone()))
}

/// `POST /api/codecs/{id}/key` (`backend/codecs.py:175-188`).
pub async fn set_codec_key(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected a session key string under 1024 characters")?;
    if map.len() != 1 || !map.contains_key("key") {
        return Err(ApiError::invalid_request(
            "Expected a session key string under 1024 characters",
        ));
    }
    let key = map.get("key").and_then(Value::as_str).ok_or_else(|| {
        ApiError::invalid_request("Expected a session key string under 1024 characters")
    })?;

    let mut guard = state.engine.lock();
    let configured = guard.set_codec_key(&id, key)?;
    Ok(Json(json!({ "configured": configured })))
}

fn parse_decode_options(body: Value) -> Result<Option<String>, ApiError> {
    let map = error::expect_object(body, "Expected optional codecId")?;
    for key in map.keys() {
        if key != "codecId" {
            return Err(ApiError::invalid_request("Expected optional codecId"));
        }
    }
    match map.get("codecId") {
        None => Ok(None),
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| ApiError::invalid_request("Expected optional codecId"))?;
            Ok(Some(s.to_string()))
        }
    }
}

/// `POST /api/records/{id}/decode` (`backend/codecs.py:190-211`).
pub async fn decode_record(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let codec_id = parse_decode_options(body)?;
    let (url, resp_msg, req_ctx, codecs, codec_keys) = {
        let guard = state.engine.lock();
        let rec = guard
            .records
            .get(&id)
            .ok_or_else(|| ApiError::not_found("Not Found"))?;
        let resp = rec
            .response
            .clone()
            .ok_or_else(|| ApiError::invalid_request("Response body unavailable"))?;
        (
            rec.url.clone(),
            resp,
            rec.request.clone(),
            guard.codecs.clone(),
            guard.codec_keys.clone(),
        )
    };

    let executor = state.proxy.script_executor();
    let result = tokio::task::spawn_blocking(move || {
        codecs::decode_message(
            &codecs,
            &codec_keys,
            Some(executor.as_ref()),
            &url,
            &resp_msg,
            codec_id.as_deref(),
            req_ctx.as_ref(),
        )
    })
    .await
    .map_err(|err| {
        ApiError::from(CoreError::Internal(format!(
            "Record decode task failed: {err}"
        )))
    })??;
    Ok(Json(serde_json::to_value(result).map_err(CoreError::from)?))
}

/// `POST /api/pending/{token}/decode` (`backend/codecs.py:190-211`).
pub async fn decode_pending(
    State(state): State<ApiState>,
    Path(token): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let codec_id = parse_decode_options(body)?;
    let (url, resp_msg, req_ctx, codecs, codec_keys) = {
        let guard = state.engine.lock();
        let entry = guard
            .get_pending_gate(&token)
            .ok_or_else(|| ApiError::conflict_http("Breakpoint is no longer pending"))?;
        if entry.gate.stage != "response" {
            return Err(ApiError::invalid_request(
                "Only response bodies support codecs",
            ));
        }
        let resp: HttpMessage = serde_json::from_value(entry.gate.value.clone())
            .map_err(|_| ApiError::invalid_request("Response body unavailable"))?;
        let req_ctx = guard
            .records
            .get(&entry.gate.record_id)
            .and_then(|r| r.request.clone());
        (
            entry.gate.url.clone().unwrap_or_default(),
            resp,
            req_ctx,
            guard.codecs.clone(),
            guard.codec_keys.clone(),
        )
    };

    let executor = state.proxy.script_executor();
    let result = tokio::task::spawn_blocking(move || {
        codecs::decode_message(
            &codecs,
            &codec_keys,
            Some(executor.as_ref()),
            &url,
            &resp_msg,
            codec_id.as_deref(),
            req_ctx.as_ref(),
        )
    })
    .await
    .map_err(|err| {
        ApiError::from(CoreError::Internal(format!(
            "Pending decode task failed: {err}"
        )))
    })??;
    Ok(Json(serde_json::to_value(result).map_err(CoreError::from)?))
}

/// `GET /api/productivity` (`backend/productivity.py:365-384`).
pub async fn get_productivity(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    Ok(Json(json!({
        "revision": guard.productivity_revision,
        "config": guard.productivity,
    })))
}

/// `PUT /api/productivity` (`backend/productivity.py:365-384`).
pub async fn put_productivity(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let mut map = error::expect_object(body, "Expected configuration and revision")?;
    if map.len() != 2 || !map.contains_key("revision") {
        return Err(ApiError::invalid_request(
            "Expected configuration and revision",
        ));
    }
    let rev_u64 = map
        .get("revision")
        .and_then(Value::as_u64)
        .ok_or_else(|| ApiError::invalid_request("Expected configuration and revision"))?;
    let Some(cfg_val) = map.remove("config") else {
        return Err(ApiError::invalid_request(
            "Expected configuration and revision",
        ));
    };
    {
        let guard = state.engine.lock();
        if rev_u64 != guard.productivity_revision {
            return Err(ApiError::conflict_http(
                "Tools changed elsewhere. Reload before saving.",
            ));
        }
    }
    let config = ProductivityConfig::from_legacy_value(cfg_val)?;

    let mut guard = state.engine.lock();
    let (new_rev, saved) = guard
        .put_productivity(rev_u64, config)
        .map_err(|err| match err {
            CoreError::Conflict { message, .. } => ApiError::conflict_http(message),
            other => ApiError::from(other),
        })?;
    Ok(Json(json!({
        "revision": new_rev,
        "config": saved,
    })))
}

/// `GET /api/analysis` (`backend/productivity.py:386-397`).
pub async fn get_analysis(
    State(state): State<ApiState>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let start: isize = query
        .get("offset")
        .map(String::as_str)
        .unwrap_or("0")
        .parse()
        .map_err(|_| ApiError::invalid_request("Invalid analysis page"))?;
    let size: isize = query
        .get("limit")
        .map(String::as_str)
        .unwrap_or("50")
        .parse()
        .map_err(|_| ApiError::invalid_request("Invalid analysis page"))?;
    if start < 0 || !(1..=100).contains(&size) {
        return Err(ApiError::invalid_request("Invalid analysis page"));
    }
    let start = start as usize;
    let size = size as usize;
    let record_filter = query
        .get("recordId")
        .map(String::as_str)
        .filter(|s| !s.is_empty());

    let mut guard = state.engine.lock();
    let mut ordered: Vec<(String, f64)> = guard
        .records
        .iter()
        .filter(|(id, _)| record_filter.is_none_or(|target| id.as_str() == target))
        .map(|(id, r)| (id.clone(), r.started_at))
        .collect();
    ordered.sort_by(|a, b| b.1.total_cmp(&a.1));

    let total = ordered.len();
    let end = (start.saturating_add(size)).min(total);
    let slice = if start < total {
        &ordered[start..end]
    } else {
        &[]
    };

    let mut rows = Vec::with_capacity(slice.len());
    for (rec_id, _) in slice {
        rows.push(guard.analyze_record(rec_id, None)?);
    }
    let next_offset = if start + size < total {
        Some(start + size)
    } else {
        None
    };

    Ok(Json(json!({
        "rows": rows,
        "total": total,
        "offset": start,
        "nextOffset": next_offset,
    })))
}

/// `GET /api/journeys` — group captures into correlated journeys.
pub async fn get_journeys(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    let refs: Vec<&_> = guard.records.values().collect();
    let clusters = productivity::group_journeys(&refs, &guard.productivity);
    Ok(Json(json!({ "journeys": clusters })))
}
