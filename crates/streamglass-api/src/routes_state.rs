//! State polling, pending breakpoint gates, settings, wake, LAN guard, and CA certificate routes.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use streamglass_core::lan_guard;
use streamglass_core::models;
use streamglass_core::storage;
use streamglass_core::{CoreError, DecodedGateEdit, GateResolution, SettingsUpdate};

use crate::ApiState;
use crate::error::{self, ApiError, ApiJson};

fn matches_if_none_match(header_val: &str, current_etag: &str) -> bool {
    header_val.split(',').any(|candidate| {
        let trimmed = candidate.trim();
        if trimmed == "*" {
            return true;
        }
        let unweak = trimmed.strip_prefix("W/").unwrap_or(trimmed);
        let unquoted = unweak
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(unweak);
        unquoted == current_etag
    })
}

/// `GET /api/state` (`?since=...`, `?etag=...`, `If-None-Match` -> 304).
pub async fn get_state(
    State(state): State<ApiState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let since = query.get("since").map(String::as_str);
    let (etag, body, closed) = {
        let mut guard = state.engine.lock();
        let (etag, body) = guard.state_json(since)?;
        (etag, body, guard.take_closed_lan_connections())
    };
    state.proxy.close_connection_ids(&closed);

    if query.get("etag").map(String::as_str) == Some(etag.as_str()) {
        return Ok(Json(json!({ "unchanged": true, "etag": etag })).into_response());
    }

    if let Some(if_none_match) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok())
        && matches_if_none_match(if_none_match, &etag)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(header_value) = HeaderValue::from_str(&format!("\"{etag}\"")) {
            response.headers_mut().insert(ETAG, header_value);
        }
        return Ok(response);
    }

    let mut response = (
        StatusCode::OK,
        [(CONTENT_TYPE, "application/json; charset=utf-8")],
        body,
    )
        .into_response();
    if let Ok(header_value) = HeaderValue::from_str(&format!("\"{etag}\"")) {
        response.headers_mut().insert(ETAG, header_value);
    }
    Ok(response)
}

/// `GET /api/pending` (`backend/api.py:61-62`).
pub async fn get_pending(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    Ok(Json(json!({
        "capturePaused": guard.settings.capture_paused,
        "pending": guard.pending_summary(),
    })))
}

/// `POST /api/pending/{token}/approval` (`backend/api.py:440-447`).
pub async fn pending_approval(
    State(state): State<ApiState>,
    Path(token): Path<String>,
    ApiJson(value): ApiJson,
) -> Result<Json<Value>, ApiError> {
    if state.engine.lock().get_pending_gate(&token).is_none() {
        return Err(ApiError::conflict(
            "stale_gate",
            "Breakpoint is no longer pending",
        ));
    }
    if !value.is_object() {
        return Err(ApiError::invalid_request("Edited value must be an object"));
    }
    let (edited, decoded) = if let Some(decoded) = value.get("decoded") {
        let decoded: DecodedGateEdit = serde_json::from_value(decoded.clone()).map_err(|_| {
            ApiError::invalid_request(
                "Decoded edits require a response breakpoint and codecId/body",
            )
        })?;
        let edited = value.get("value").cloned();
        if edited.as_ref().is_some_and(|v| !v.is_object()) {
            return Err(ApiError::invalid_request("Edited value must be an object"));
        }
        (edited, Some(decoded))
    } else {
        (Some(value), None)
    };
    let approval = state
        .proxy
        .compute_gate_approval_with_decoded(&token, edited, decoded)?;
    Ok(Json(json!({ "approval": approval })))
}

/// `POST /api/pending/{token}` and `POST /api/pending/{token}/resolve` (`backend/api.py:449-481`).
pub async fn resolve_pending(
    State(state): State<ApiState>,
    Path(token): Path<String>,
    ApiJson(decision): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(decision, "action must be continue or drop")?;
    if state.engine.lock().get_pending_gate(&token).is_none() {
        return Err(ApiError::conflict(
            "stale_gate",
            "Breakpoint is no longer pending",
        ));
    }
    let action = map.get("action").and_then(Value::as_str).unwrap_or("");
    let resolution = match action {
        "drop" => GateResolution::Drop,
        "continue" => {
            let has_value = map.contains_key("value");
            let value = if has_value {
                let v = map.get("value").cloned().unwrap_or(Value::Null);
                if !v.is_object() {
                    return Err(ApiError::invalid_request("Edited value must be an object"));
                }
                Some(v)
            } else {
                None
            };

            let decoded = match map.get("decoded") {
                None | Some(Value::Null) => None,
                Some(d) => {
                    let obj = d.as_object().ok_or_else(|| {
                        ApiError::invalid_request(
                            "Decoded edits require a response breakpoint and codecId/body",
                        )
                    })?;
                    if obj.len() != 2
                        || !obj.get("codecId").is_some_and(Value::is_string)
                        || !obj.get("body").is_some_and(Value::is_string)
                    {
                        return Err(ApiError::invalid_request(
                            "Decoded edits require a response breakpoint and codecId/body",
                        ));
                    }
                    let parsed: DecodedGateEdit =
                        serde_json::from_value(d.clone()).map_err(|_| {
                            ApiError::invalid_request(
                                "Decoded edits require a response breakpoint and codecId/body",
                            )
                        })?;
                    Some(parsed)
                }
            };

            let mcp =
                map.get("mcp") == Some(&Value::Bool(true)) && (has_value || decoded.is_some());
            let approval = match map.get("approval") {
                Some(Value::String(s)) => Some(s.clone()),
                _ => None,
            };

            GateResolution::Continue {
                value,
                decoded,
                mcp,
                approval,
            }
        }
        _ => return Err(ApiError::invalid_request("action must be continue or drop")),
    };

    let proxy = state.proxy.clone();
    tokio::task::spawn_blocking(move || proxy.resolve_gate(&token, resolution))
        .await
        .map_err(|err| {
            ApiError::from(CoreError::Internal(format!(
                "Gate resolution task failed: {err}"
            )))
        })??;
    Ok(Json(json!({ "ok": true })))
}

fn settings_response_value(
    state: &ApiState,
    interrupted: Option<usize>,
) -> Result<Value, ApiError> {
    let guard = state.engine.lock();
    let mut val = serde_json::to_value(&guard.settings).map_err(CoreError::from)?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("proxyRunning".to_string(), Value::Bool(guard.proxy_running));
        obj.insert(
            "proxyError".to_string(),
            Value::String(guard.proxy_error.clone()),
        );
        if let Some(count) = interrupted {
            obj.insert(
                "interruptedConnections".to_string(),
                Value::Number(count.into()),
            );
        }
    }
    Ok(val)
}

/// `GET /api/settings`
pub async fn get_settings(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(settings_response_value(&state, None)?))
}

/// `PUT /api/settings` (`backend/api.py:116-186`).
pub async fn put_settings(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let mut map = error::expect_object(body, "Unknown settings")?;

    let mcp_tls_baseline = if let Some(val) = map.remove("mcpTlsBaseline") {
        let arr = val
            .as_array()
            .ok_or_else(|| ApiError::invalid_request("Expected the prior TLS domain patterns"))?;
        let mut items = Vec::with_capacity(arr.len());
        for entry in arr {
            let s = entry.as_str().ok_or_else(|| {
                ApiError::invalid_request("Expected the prior TLS domain patterns")
            })?;
            items.push(s.to_string());
        }
        let baseline_set: HashSet<&str> = items.iter().map(String::as_str).collect();
        let guard = state.engine.lock();
        let current_set: HashSet<&str> = guard
            .settings
            .tls_domains
            .iter()
            .map(String::as_str)
            .collect();
        if baseline_set != current_set {
            return Err(ApiError::conflict(
                "revision_conflict",
                "TLS patterns changed. Read settings again before editing.",
            ));
        }
        Some(items)
    } else {
        None
    };

    if let Some(running) = map.remove("running") {
        map.insert("proxyEnabled".to_string(), running);
    }

    const ALLOWED_SETTINGS_KEYS: &[&str] = &[
        "capturePaused",
        "proxyEnabled",
        "proxyPort",
        "listenHost",
        "tlsDomains",
        "lanDevices",
        "lanDeviceExpiry",
        "lanAllowedDestinations",
        "inspectedStorageMiB",
        "exportIncludeMetadata",
    ];
    for key in map.keys() {
        if !ALLOWED_SETTINGS_KEYS.contains(&key.as_str()) {
            return Err(ApiError::invalid_request("Unknown settings"));
        }
    }

    let capture_paused = match map.get("capturePaused") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| ApiError::invalid_request("capturePaused must be boolean"))?,
        ),
    };
    let proxy_enabled = match map.get("proxyEnabled") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| ApiError::invalid_request("proxyEnabled must be boolean"))?,
        ),
    };
    let lan_device_expiry = match map.get("lanDeviceExpiry") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| ApiError::invalid_request("lanDeviceExpiry must be boolean"))?,
        ),
    };
    let export_include_metadata =
        match map.get("exportIncludeMetadata") {
            None => None,
            Some(v) => Some(v.as_bool().ok_or_else(|| {
                ApiError::invalid_request("exportIncludeMetadata must be boolean")
            })?),
        };

    let proxy_port = match map.get("proxyPort") {
        None => None,
        Some(v) => {
            let n = v.as_i64().ok_or_else(|| {
                ApiError::invalid_request(
                    "Proxy port must be 1024..65535 and different from management port",
                )
            })?;
            if !(1024..=65535).contains(&n) || n as u16 == state.config.port {
                return Err(ApiError::invalid_request(
                    "Proxy port must be 1024..65535 and different from management port",
                ));
            }
            Some(n as u16)
        }
    };

    let listen_host = match map.get("listenHost") {
        None => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ApiError::invalid_request("listenHost must be 127.0.0.1 or 0.0.0.0")
            })?;
            if s != "127.0.0.1" && s != "0.0.0.0" {
                return Err(ApiError::invalid_request(
                    "listenHost must be 127.0.0.1 or 0.0.0.0",
                ));
            }
            Some(s.to_string())
        }
    };

    let tls_domains = match map.get("tlsDomains") {
        None => None,
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                ApiError::invalid_request("tlsDomains must contain domain wildcard patterns")
            })?;
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ApiError::invalid_request("tlsDomains must contain domain wildcard patterns")
                })?;
                list.push(s.to_string());
            }
            models::validate_tls_domains(&list)?;
            Some(list)
        }
    };

    let lan_devices = match map.get("lanDevices") {
        None => None,
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                ApiError::invalid_request("lanDevices must contain device IP addresses")
            })?;
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ApiError::invalid_request("lanDevices must contain device IP addresses")
                })?;
                list.push(s.to_string());
            }
            Some(list)
        }
    };

    let lan_allowed_destinations = match map.get("lanAllowedDestinations") {
        None => None,
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                ApiError::invalid_request(
                    "lanAllowedDestinations must contain host patterns, IP addresses or \
                     CIDR ranges",
                )
            })?;
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ApiError::invalid_request(
                        "lanAllowedDestinations must contain host patterns, IP addresses or \
                         CIDR ranges",
                    )
                })?;
                list.push(s.to_string());
            }
            Some(list)
        }
    };

    let inspected_storage_mib = match map.get("inspectedStorageMiB") {
        None => None,
        Some(v) => {
            let (low, high) = models::INSPECTED_MIB_RANGE;
            let n = v.as_i64().ok_or_else(|| {
                ApiError::invalid_request(format!(
                    "inspectedStorageMiB must be an integer from {low} to {high}"
                ))
            })?;
            if !(low as i64..=high as i64).contains(&n) {
                return Err(ApiError::invalid_request(format!(
                    "inspectedStorageMiB must be an integer from {low} to {high}"
                )));
            }
            Some(n as u32)
        }
    };

    let update = SettingsUpdate {
        capture_paused,
        proxy_enabled,
        running: None,
        proxy_port,
        listen_host,
        tls_domains,
        mcp_tls_baseline,
        lan_devices,
        lan_device_expiry,
        lan_allowed_destinations,
        inspected_storage_mib,
        export_include_metadata,
    };

    let outcome = state.proxy.apply_settings_update(update).await?;
    Ok(Json(settings_response_value(
        &state,
        Some(outcome.closed_connection_ids.len()),
    )?))
}

/// `POST /api/wake` (`backend/api.py:188-190`).
pub async fn wake(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let result = state.proxy.wake().await?;
    Ok(Json(serde_json::to_value(result).map_err(CoreError::from)?))
}

/// `POST /api/proxy/start`
pub async fn proxy_start(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let outcome = state
        .proxy
        .apply_settings_update(SettingsUpdate {
            proxy_enabled: Some(true),
            ..Default::default()
        })
        .await?;
    Ok(Json(settings_response_value(
        &state,
        Some(outcome.closed_connection_ids.len()),
    )?))
}

/// `POST /api/proxy/stop`
pub async fn proxy_stop(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let outcome = state
        .proxy
        .apply_settings_update(SettingsUpdate {
            proxy_enabled: Some(false),
            ..Default::default()
        })
        .await?;
    Ok(Json(settings_response_value(
        &state,
        Some(outcome.closed_connection_ids.len()),
    )?))
}

/// `POST /api/capture/pause`
pub async fn capture_pause(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let outcome = state
        .proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(true),
            ..Default::default()
        })
        .await?;
    Ok(Json(settings_response_value(
        &state,
        Some(outcome.closed_connection_ids.len()),
    )?))
}

/// `POST /api/capture/resume`
pub async fn capture_resume(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let outcome = state
        .proxy
        .apply_settings_update(SettingsUpdate {
            capture_paused: Some(false),
            ..Default::default()
        })
        .await?;
    Ok(Json(settings_response_value(
        &state,
        Some(outcome.closed_connection_ids.len()),
    )?))
}

/// `GET /api/lan`
pub async fn get_lan(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let now = storage::now_epoch_secs();
    let (lan_requests, closed_ids, lan_devices, expiry, allowed_dests) = {
        let mut guard = state.engine.lock();
        let engine = &mut *guard;
        let (lan_requests, prune) = engine.lan_guard.summary(&mut engine.settings, now);
        if !prune.expired_ips.is_empty() {
            engine.persist_config()?;
        }
        (
            lan_requests,
            prune.closed_connection_ids,
            engine.settings.lan_devices.clone(),
            engine.settings.lan_device_expiry,
            engine.settings.lan_allowed_destinations.clone(),
        )
    };

    if !closed_ids.is_empty() {
        state.proxy.close_connection_ids(&closed_ids);
    }

    Ok(Json(json!({
        "lanDevices": lan_devices,
        "lanRequests": lan_requests,
        "lanDeviceExpiry": expiry,
        "lanAllowedDestinations": allowed_dests,
        "lanDeviceTtlSeconds": lan_guard::DEVICE_TTL_SECONDS as u64,
    })))
}

/// `POST /api/lan-devices` (`backend/api.py:80-86`).
pub async fn post_lan_devices(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected device address and allow boolean")?;
    if map.len() != 2 || !map.contains_key("address") || !map.contains_key("allow") {
        return Err(ApiError::invalid_request(
            "Expected device address and allow boolean",
        ));
    }
    let address = map
        .get("address")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::invalid_request("Expected device address and allow boolean"))?;
    let allow = map
        .get("allow")
        .and_then(Value::as_bool)
        .ok_or_else(|| ApiError::invalid_request("Expected device address and allow boolean"))?;

    let now = storage::now_epoch_secs();
    let (closed_ids, lan_devices, lan_requests) = {
        let mut guard = state.engine.lock();
        let mut settings_next = guard.settings.clone();
        let decision = guard
            .lan_guard
            .decide(&mut settings_next, address, allow, now)?;
        guard.settings = settings_next;
        guard.persist_config()?;
        let engine = &mut *guard;
        let (requests, _) = engine.lan_guard.summary(&mut engine.settings, now);
        (
            decision.closed_connection_ids,
            engine.settings.lan_devices.clone(),
            requests,
        )
    };

    if !closed_ids.is_empty() {
        state.proxy.close_connection_ids(&closed_ids);
    }

    Ok(Json(json!({
        "lanDevices": lan_devices,
        "lanRequests": lan_requests,
    })))
}

/// `DELETE /api/lan-devices/{address}` — remove a LAN device and close its live connections.
pub async fn delete_lan_device(
    State(state): State<ApiState>,
    Path(address): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let normalized = lan_guard::validate_devices(&[address])?
        .into_iter()
        .next()
        .unwrap_or_default();
    let (lan_devices, lan_requests) = {
        let mut guard = state.engine.lock();
        let engine = &mut *guard;
        engine.settings.lan_devices.retain(|d| d != &normalized);
        engine.settings.lan_device_approvals.remove(&normalized);
        engine.persist_config()?;
        let now = storage::now_epoch_secs();
        let (requests, _) = engine.lan_guard.summary(&mut engine.settings, now);
        (engine.settings.lan_devices.clone(), requests)
    };

    let closed = state.proxy.close_lan_device_connections(&[normalized]);
    Ok(Json(json!({
        "lanDevices": lan_devices,
        "lanRequests": lan_requests,
        "closedConnections": closed,
    })))
}

/// `GET /api/certificate` (`backend/api.py:544-548`).
pub async fn get_certificate(State(state): State<ApiState>) -> Result<Response, ApiError> {
    let path = state.proxy.ca_cert_path().to_path_buf();
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| ApiError::not_found("CA is not ready"))?;
    Ok((
        StatusCode::OK,
        [
            (CONTENT_TYPE, "application/x-pem-file"),
            (
                CONTENT_DISPOSITION,
                "attachment; filename=\"streamglass-ca.pem\"",
            ),
        ],
        bytes,
    )
        .into_response())
}
