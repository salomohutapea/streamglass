//! Rules, rule folders, and workspace configuration routes.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use serde_json::{Map, Value, json};
use streamglass_core::models;
use streamglass_core::{
    CodecProfile, CoreError, FolderMutation, ProductivityConfig, RevisionConflict, Rule,
    RuleFolder, ScenarioConfig, ScenariosSection, TrafficRulesConfig, WorkspaceSnapshot,
};

use crate::ApiState;
use crate::error::{self, ApiError, ApiJson};

enum FolderMutationMode {
    Create,
    Update,
}

fn reject_null_keys(obj: &Map<String, Value>, keys: &[&str], msg: &str) -> Result<(), ApiError> {
    for key in keys {
        if obj.get(*key).is_some_and(Value::is_null) {
            return Err(ApiError::invalid_request(msg));
        }
    }
    Ok(())
}

pub(crate) fn parse_traffic_tools_value(val: Value) -> Result<TrafficRulesConfig, ApiError> {
    let obj = error::expect_object(val, "Expected mapLocalRules and network")?;
    if !obj.contains_key("mapLocalRules") || !obj.contains_key("network") {
        return Err(ApiError::invalid_request(
            "Expected mapLocalRules and network",
        ));
    }
    const ALLOWED_TOOLS_KEYS: &[&str] = &[
        "mapLocalRules",
        "mapRemoteRules",
        "rewriteRules",
        "blockRules",
        "network",
    ];
    for key in obj.keys() {
        if !ALLOWED_TOOLS_KEYS.contains(&key.as_str()) {
            return Err(ApiError::invalid_request(
                "Expected mapLocalRules and network",
            ));
        }
    }
    if let Some(arr) = obj.get("mapLocalRules").and_then(Value::as_array) {
        for item in arr {
            let rule = item
                .as_object()
                .ok_or_else(|| ApiError::invalid_request("Invalid Map Local rule"))?;
            reject_null_keys(
                rule,
                &["fileName", "eventDelaysMs", "headers"],
                "Invalid Map Local rule",
            )?;
        }
    }
    for (list_key, label, extra_nulls) in [
        (
            "mapRemoteRules",
            "Invalid Map Remote rule",
            &[
                "group",
                "port",
                "pathFrom",
                "pathTo",
                "keepHost",
                "headerOps",
            ][..],
        ),
        (
            "rewriteRules",
            "Invalid Rewrite rule",
            &[
                "group",
                "headerOps",
                "statusCode",
                "bodyFind",
                "bodyReplace",
            ][..],
        ),
        ("blockRules", "Invalid Block rule", &["group", "body"][..]),
    ] {
        if let Some(val) = obj.get(list_key) {
            let arr = val
                .as_array()
                .ok_or_else(|| ApiError::invalid_request(label))?;
            for item in arr {
                let rule = item
                    .as_object()
                    .ok_or_else(|| ApiError::invalid_request(label))?;
                reject_null_keys(rule, extra_nulls, label)?;
                if let Some(ops) = rule.get("headerOps").and_then(Value::as_array) {
                    for op in ops {
                        if let Some(op_obj) = op.as_object() {
                            reject_null_keys(op_obj, &["value"], "Invalid header operation")?;
                        }
                    }
                }
            }
        }
    }
    let net_obj = obj
        .get("network")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::invalid_request("Invalid network profile fields"))?;
    const NETWORK_KEYS: &[&str] = &[
        "enabled",
        "delayMs",
        "downloadKbps",
        "uploadKbps",
        "hostPattern",
        "deviceId",
    ];
    if net_obj.len() != NETWORK_KEYS.len() || !NETWORK_KEYS.iter().all(|k| net_obj.contains_key(*k))
    {
        return Err(ApiError::invalid_request("Invalid network profile fields"));
    }

    let cfg: TrafficRulesConfig = serde_json::from_value(Value::Object(obj))
        .map_err(|e| ApiError::invalid_request(format!("Invalid traffic tools config: {e}")))?;
    Ok(cfg)
}

pub(crate) fn parse_rules_value(val: &Value) -> Result<Vec<Rule>, ApiError> {
    let rules_arr = val
        .as_array()
        .ok_or_else(|| ApiError::invalid_request("Expected at most 500 rules"))?;

    let mut rules = Vec::with_capacity(rules_arr.len());
    for item in rules_arr {
        let obj = item
            .as_object()
            .ok_or_else(|| ApiError::invalid_request("Each rule needs a unique string id"))?;
        if !obj.get("id").is_some_and(Value::is_string) {
            return Err(ApiError::invalid_request(
                "Each rule needs a unique string id",
            ));
        }
        if !obj.get("pattern").is_some_and(Value::is_string) {
            return Err(ApiError::invalid_request(
                "Each rule needs a URL wildcard pattern",
            ));
        }
        if !obj.get("stages").is_some_and(Value::is_array) {
            return Err(ApiError::invalid_request("Invalid rule stages"));
        }
        if let Some(m) = obj.get("method")
            && !m.is_string()
        {
            return Err(ApiError::invalid_request("method must be a string"));
        }
        if let Some(s) = obj.get("script")
            && !s.is_string()
        {
            return Err(ApiError::invalid_request("script must be a string"));
        }
        for key in ["breakpoint", "enabled"] {
            if let Some(v) = obj.get(key)
                && !v.is_boolean()
            {
                return Err(ApiError::invalid_request(format!("{key} must be boolean")));
            }
        }
        if let Some(o) = obj.get("order") {
            let f = o
                .as_f64()
                .ok_or_else(|| ApiError::invalid_request("Rule order must be a finite number"))?;
            if !models::valid_order(f) {
                return Err(ApiError::invalid_request(
                    "Rule order must be a finite number",
                ));
            }
        }
        if let Some(folder_id) = obj.get("folderId")
            && !folder_id.is_string()
        {
            return Err(ApiError::invalid_request(
                "folderId must reference a folder of the rule's kind",
            ));
        }
        let rule: Rule = serde_json::from_value(item.clone())
            .map_err(|e| ApiError::invalid_request(format!("Invalid rule: {e}")))?;
        rules.push(rule);
    }
    Ok(rules)
}

pub(crate) fn parse_folders_value(val: &Value) -> Result<Vec<RuleFolder>, ApiError> {
    let arr = val
        .as_array()
        .ok_or_else(|| ApiError::invalid_request("Expected at most 500 folders"))?;
    const FOLDER_KEYS: &[&str] = &[
        "id", "name", "kind", "parentId", "enabled", "expanded", "order",
    ];
    let mut folders = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| ApiError::invalid_request("Expected folder id, name and kind"))?;
        if !obj.contains_key("id") || !obj.contains_key("name") || !obj.contains_key("kind") {
            return Err(ApiError::invalid_request(
                "Expected folder id, name and kind",
            ));
        }
        for key in obj.keys() {
            if !FOLDER_KEYS.contains(&key.as_str()) {
                return Err(ApiError::invalid_request(
                    "Expected folder id, name and kind",
                ));
            }
        }
        for key in ["enabled", "expanded"] {
            if let Some(v) = obj.get(key)
                && !v.is_boolean()
            {
                return Err(ApiError::invalid_request(format!(
                    "Folder {key} must be boolean"
                )));
            }
        }
        if let Some(v) = obj.get("order") {
            let f = v
                .as_f64()
                .ok_or_else(|| ApiError::invalid_request("Folder order must be a finite number"))?;
            if !models::valid_order(f) {
                return Err(ApiError::invalid_request(
                    "Folder order must be a finite number",
                ));
            }
        }
        if let Some(v) = obj.get("parentId")
            && !v.is_string()
        {
            return Err(ApiError::invalid_request(
                "Folder parentId must be a folder id",
            ));
        }
        let folder: RuleFolder = serde_json::from_value(item.clone())
            .map_err(|e| ApiError::invalid_request(format!("Invalid folders: {e}")))?;
        folders.push(folder);
    }
    Ok(folders)
}

pub(crate) fn parse_scenarios_rules(rules_val: &Value) -> Result<Vec<ScenarioConfig>, ApiError> {
    let rules_arr = rules_val
        .as_array()
        .ok_or_else(|| ApiError::invalid_request("Expected at most 100 scenario rules"))?;
    let mut rules = Vec::with_capacity(rules_arr.len());
    for item in rules_arr {
        let obj = item
            .as_object()
            .ok_or_else(|| ApiError::invalid_request("Invalid scenario rule"))?;
        if !obj.get("enabled").is_some_and(Value::is_boolean) {
            return Err(ApiError::invalid_request(
                "Scenario ids must be unique and enabled boolean",
            ));
        }
        for num_key in ["eventCount", "delayMs", "statusCode"] {
            if let Some(v) = obj.get(num_key)
                && v.as_u64().is_none()
            {
                return Err(ApiError::invalid_request(format!(
                    "Invalid scenario {num_key}"
                )));
            }
        }
        let parsed: ScenarioConfig = serde_json::from_value(item.clone())
            .map_err(|_| ApiError::invalid_request("Invalid scenario rule"))?;
        rules.push(parsed);
    }
    Ok(rules)
}

pub(crate) fn parse_codecs_value(val: &Value) -> Result<Vec<CodecProfile>, ApiError> {
    let arr = val
        .as_array()
        .ok_or_else(|| ApiError::invalid_request("Expected at most 100 codecs"))?;
    let mut profiles = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object().ok_or_else(|| {
            ApiError::invalid_request("Unknown codec field; keys must use the session key endpoint")
        })?;
        for bool_key in ["enabled", "allowEditing"] {
            if let Some(v) = obj.get(bool_key)
                && !v.is_boolean()
            {
                return Err(ApiError::invalid_request(format!(
                    "Invalid codec {bool_key}"
                )));
            }
        }
        for str_key in [
            "bundleId",
            "decodeSource",
            "encodeSource",
            "compression",
            "keyFormat",
        ] {
            if let Some(v) = obj.get(str_key)
                && !v.is_string()
            {
                return Err(ApiError::invalid_request(format!(
                    "Invalid codec {str_key}"
                )));
            }
        }
        let p: CodecProfile = serde_json::from_value(item.clone()).map_err(|_| {
            ApiError::invalid_request("Unknown codec field; keys must use the session key endpoint")
        })?;
        profiles.push(p);
    }
    Ok(profiles)
}

/// `GET /api/rules`
pub async fn get_rules(State(state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let guard = state.engine.lock();
    Ok(Json(json!({
        "rules": guard.rules,
        "revision": guard.rules_revision,
    })))
}

/// `PUT /api/rules` (`backend/api.py:221-233`).
pub async fn put_rules(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let map = error::expect_object(body, "Expected rules and a nonnegative integer revision")?;
    if !map.contains_key("revision") {
        return Err(ApiError::revision_required(
            "Read rulesRevision from /api/state and include it when saving rules.",
        ));
    }
    let Some(rules_val) = map.get("rules").filter(|_| map.len() == 2) else {
        return Err(ApiError::invalid_request(
            "Expected rules and a nonnegative integer revision",
        ));
    };
    let rev = map.get("revision").and_then(Value::as_u64).ok_or_else(|| {
        ApiError::invalid_request("Expected rules and a nonnegative integer revision")
    })?;
    {
        let guard = state.engine.lock();
        if rev != guard.rules_revision {
            return Err(ApiError::from(CoreError::RevisionConflict(
                RevisionConflict {
                    code: "revision_conflict".to_string(),
                    message:
                        "Rules changed in another window or MCP client. Reload rules before saving."
                            .to_string(),
                    conflict_key: Some("rulesRevision".to_string()),
                    current_revision: Some(guard.rules_revision),
                },
            )));
        }
    }
    let rules = parse_rules_value(rules_val)?;

    let mut guard = state.engine.lock();
    let (saved, new_rev) = guard.put_rules(Some(rev), rules)?;
    Ok(Json(json!({ "rules": saved, "revision": new_rev })))
}

/// `POST /api/rules/import` (`backend/api.py:235-268`).
pub async fn import_rules(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<Value>, ApiError> {
    let Some(bundles) = body.as_array() else {
        return Err(ApiError::invalid_request(
            "Choose one or more Streamglass rule files",
        ));
    };
    let summary = state.engine.lock().import_rule_bundles(bundles)?;
    Ok(Json(
        serde_json::to_value(summary).map_err(CoreError::from)?,
    ))
}

fn parse_folder_mutation(
    map: &Map<String, Value>,
    mode: FolderMutationMode,
) -> Result<FolderMutation, ApiError> {
    let is_create = matches!(mode, FolderMutationMode::Create);
    let err_msg = match mode {
        FolderMutationMode::Create => "Expected folder name and kind",
        FolderMutationMode::Update => "Expected folder name",
    };
    if map.is_empty() {
        return Err(ApiError::invalid_request(err_msg));
    }
    let allowed: &[&str] = match mode {
        FolderMutationMode::Create => &["name", "kind", "parentId", "enabled", "expanded", "order"],
        FolderMutationMode::Update => &["name", "parentId", "enabled", "expanded", "order"],
    };
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::invalid_request(err_msg));
        }
    }
    if is_create && (!map.contains_key("name") || !map.contains_key("kind")) {
        return Err(ApiError::invalid_request(err_msg));
    }

    let name = match map.get("name") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| {
                    ApiError::invalid_request("Folder name must contain 1..128 characters")
                })?
                .to_string(),
        ),
    };
    let kind = match map.get("kind") {
        None => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| {
                    ApiError::invalid_request("Folder kind must be breakpoints or scripts")
                })?
                .to_string(),
        ),
    };
    let parent_id = match map.get("parentId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => {
            return Err(ApiError::invalid_request(
                "Folder parentId must be a folder id",
            ));
        }
    };
    let enabled = match map.get("enabled") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| ApiError::invalid_request("Folder enabled must be boolean"))?,
        ),
    };
    let expanded = match map.get("expanded") {
        None => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| ApiError::invalid_request("Folder expanded must be boolean"))?,
        ),
    };
    let order = match map.get("order") {
        None => None,
        Some(v) => {
            let f = v
                .as_f64()
                .ok_or_else(|| ApiError::invalid_request("Folder order must be a finite number"))?;
            if !models::valid_order(f) {
                return Err(ApiError::invalid_request(
                    "Folder order must be a finite number",
                ));
            }
            Some(f)
        }
    };

    Ok(FolderMutation {
        name,
        kind,
        parent_id,
        enabled,
        expanded,
        order,
    })
}

/// `POST /api/folders` (`backend/api.py:298-353`).
pub async fn create_folder(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<(StatusCode, Json<RuleFolder>), ApiError> {
    let map = error::expect_object(body, "Expected folder name and kind")?;
    let mutation = parse_folder_mutation(&map, FolderMutationMode::Create)?;
    let mut guard = state.engine.lock();
    let folder = guard.create_folder(mutation)?;
    Ok((StatusCode::CREATED, Json(folder)))
}

/// `PATCH /api/folders/{id}` (`backend/api.py:298-353`).
pub async fn patch_folder(
    State(state): State<ApiState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson,
) -> Result<Json<RuleFolder>, ApiError> {
    if !state.engine.lock().folders.iter().any(|f| f.id == id) {
        return Err(ApiError::not_found("Folder not found"));
    }
    let map = error::expect_object(body, "Expected folder name")?;
    let mutation = parse_folder_mutation(&map, FolderMutationMode::Update)?;
    let mut guard = state.engine.lock();
    let folder = guard.update_folder(&id, mutation)?;
    Ok(Json(folder))
}

/// `DELETE /api/folders/{id}` (`backend/api.py:298-353`).
pub async fn delete_folder(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let mut guard = state.engine.lock();
    guard.delete_folder(&id)?;
    Ok(Json(json!({ "ok": true })))
}

/// `GET /api/workspace-config` (`backend/api.py:235-241`).
pub async fn get_workspace_config(
    State(state): State<ApiState>,
) -> Result<Json<WorkspaceSnapshot>, ApiError> {
    let guard = state.engine.lock();
    Ok(Json(guard.workspace_snapshot()))
}

/// `PUT /api/workspace-config` and `POST /api/workspaces/apply` (`backend/api.py:242-288`).
pub async fn put_workspace_config(
    State(state): State<ApiState>,
    ApiJson(body): ApiJson,
) -> Result<Json<WorkspaceSnapshot>, ApiError> {
    let mut map = error::expect_object(body, "Expected workspace configuration fields only")?;
    const ALLOWED_KEYS: &[&str] = &[
        "tlsDomains",
        "rules",
        "folders",
        "trafficTools",
        "scenarios",
        "codecs",
        "productivity",
    ];
    for key in map.keys() {
        if !ALLOWED_KEYS.contains(&key.as_str()) {
            return Err(ApiError::invalid_request(
                "Expected workspace configuration fields only",
            ));
        }
    }

    let (
        Some(tls_val),
        Some(folders_val),
        Some(rules_val),
        Some(tools_val),
        Some(scenarios_val),
        Some(codecs_val),
    ) = (
        map.remove("tlsDomains"),
        map.remove("folders"),
        map.remove("rules"),
        map.remove("trafficTools"),
        map.remove("scenarios"),
        map.remove("codecs"),
    )
    else {
        return Err(ApiError::invalid_request(
            "Expected workspace configuration fields only",
        ));
    };

    let tls_arr = tls_val.as_array().ok_or_else(|| {
        ApiError::invalid_request("tlsDomains must contain domain wildcard patterns")
    })?;
    let mut tls_domains = Vec::with_capacity(tls_arr.len());
    for item in tls_arr {
        let s = item.as_str().ok_or_else(|| {
            ApiError::invalid_request("tlsDomains must contain domain wildcard patterns")
        })?;
        tls_domains.push(s.to_string());
    }
    models::validate_tls_domains(&tls_domains)?;

    let folders = parse_folders_value(&folders_val)?;
    let rules = parse_rules_value(&rules_val)?;
    let traffic_tools = parse_traffic_tools_value(tools_val)?;

    let scenarios_obj = error::expect_object(scenarios_val, "Expected at most 100 scenario rules")?;
    let Some(scenarios_rules_val) = scenarios_obj
        .get("rules")
        .filter(|_| scenarios_obj.len() == 1)
    else {
        return Err(ApiError::invalid_request(
            "Expected at most 100 scenario rules",
        ));
    };
    let scenarios = ScenariosSection {
        rules: parse_scenarios_rules(scenarios_rules_val)?,
    };

    let codecs = parse_codecs_value(&codecs_val)?;

    let productivity = match map.remove("productivity") {
        None => ProductivityConfig::default(),
        Some(v) => ProductivityConfig::from_legacy_value(v)?,
    };

    let snapshot = WorkspaceSnapshot {
        tls_domains,
        rules,
        folders,
        traffic_tools,
        scenarios,
        codecs,
        productivity,
    };

    let (applied, prev_tls) = {
        let mut guard = state.engine.lock();
        let prev = guard.settings.tls_domains.clone();
        let applied = guard.apply_workspace(snapshot)?;
        (applied, prev)
    };

    state.proxy.interrupt_newly_inspected_tunnels(&prev_tls);
    Ok(Json(applied))
}
