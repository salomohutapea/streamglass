//! Generated Map Remote, Rewrite, Block, and group-toggle MCP tools
//! (`electron/mcp-traffic-rules.mjs` 1-to-1 port).

use std::sync::Arc;

use serde_json::{Map, Value, json};
use streamglass_core::{BlockRule, HeaderOp, MapRemoteRule, RewriteRule, TrafficRulesConfig};

use crate::tools::{self, ToolAnnotations, ToolDefinition, ToolDispatchError, ToolRegistry};

/// Approval warning sentence shared across MCP tool descriptions that gate user confirmation.
pub const APPROVAL_SENTENCE: &str = concat!(
    "Needs the user's approval: Streamglass shows an Allow/Deny dialog and this call waits ",
    "until they answer, up to 2 minutes. Tell the user to approve it in the Streamglass window ",
    "before or while calling; a denied or unanswered request returns an error and must not be ",
    "retried without asking them.",
);

/// Sentence appended to traffic-rule mutation tool descriptions explaining interactive approval.
#[must_use]
pub fn traffic_approval_sentence() -> String {
    format!(
        "Enabling or changing a redirect or response rewrite {}",
        tools::lower_first(APPROVAL_SENTENCE)
    )
}

#[derive(Clone, Copy)]
enum TrafficKind {
    MapRemote,
    Rewrite,
    Block,
}

impl TrafficKind {
    fn label(self) -> &'static str {
        match self {
            Self::MapRemote => "Map Remote",
            Self::Rewrite => "Rewrite",
            Self::Block => "Block",
        }
    }

    fn tool_prefix(self) -> &'static str {
        match self {
            Self::MapRemote => "map_remote",
            Self::Rewrite => "rewrite",
            Self::Block => "block",
        }
    }

    fn requires_approval_note(self) -> bool {
        !matches!(self, Self::Block)
    }

    fn description(self) -> &'static str {
        match self {
            Self::MapRemote => concat!(
                "Redirect matching requests to another scheme/host/port, optionally rewriting a ",
                "path prefix and preserving the rest of the path and query. headerOps set or ",
                "remove headers (for example Authorization, Cookie, X-Session-Id) on redirected ",
                "requests only, so staging and production credentials stay separate. port 0 means ",
                "the scheme default; keepHost keeps the original Host header.",
            ),
            Self::Rewrite => concat!(
                "Modify request headers, or response headers/status code and literal (not regex) ",
                "UTF-8 text in complete bodies of at most 8 MiB. Streamed, SSE, binary and ",
                "larger bodies are forwarded unchanged. Request rules support headers only; ",
                "statusCode 0 keeps the status.",
            ),
            Self::Block => concat!(
                "Answer matching requests with a synthetic 4xx/5xx response (action respond) or ",
                "close the connection (action close) without contacting the origin.",
            ),
        }
    }

    fn rule_schema(self) -> Value {
        let mut props = Map::new();
        props.insert(
            "id".into(),
            json!({ "type": "string", "minLength": 1, "maxLength": 256 }),
        );
        props.insert(
            "name".into(),
            json!({ "type": "string", "minLength": 1, "maxLength": 256 }),
        );
        props.insert("enabled".into(), json!({ "type": "boolean" }));
        props.insert(
            "pattern".into(),
            json!({ "type": "string", "minLength": 1, "maxLength": 4096 }),
        );
        props.insert(
            "method".into(),
            json!({ "type": "string", "minLength": 1, "maxLength": 64 }),
        );
        props.insert("group".into(), json!({ "type": "string", "maxLength": 64 }));

        let mut required = vec!["id", "name", "enabled", "pattern", "method"];
        let header_ops_schema = json!({
            "type": "array",
            "maxItems": 50,
            "items": {
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["set", "remove"] },
                    "name": { "type": "string", "minLength": 1, "maxLength": 256 },
                    "value": { "type": "string", "maxLength": 8192 }
                },
                "required": ["op", "name"]
            }
        });

        match self {
            Self::MapRemote => {
                props.insert(
                    "scheme".into(),
                    json!({ "type": "string", "enum": ["http", "https"] }),
                );
                props.insert(
                    "host".into(),
                    json!({ "type": "string", "minLength": 1, "maxLength": 253 }),
                );
                props.insert(
                    "port".into(),
                    json!({ "type": "integer", "minimum": 0, "maximum": 65535 }),
                );
                props.insert(
                    "pathFrom".into(),
                    json!({ "type": "string", "maxLength": 2048 }),
                );
                props.insert(
                    "pathTo".into(),
                    json!({ "type": "string", "maxLength": 2048 }),
                );
                props.insert("keepHost".into(), json!({ "type": "boolean" }));
                props.insert("headerOps".into(), header_ops_schema);
                required.extend([
                    "scheme",
                    "host",
                    "port",
                    "pathFrom",
                    "pathTo",
                    "keepHost",
                    "headerOps",
                ]);
            }
            Self::Rewrite => {
                props.insert(
                    "phase".into(),
                    json!({ "type": "string", "enum": ["request", "response"] }),
                );
                props.insert("headerOps".into(), header_ops_schema);
                props.insert(
                    "statusCode".into(),
                    json!({ "type": "integer", "minimum": 0, "maximum": 599 }),
                );
                props.insert(
                    "bodyFind".into(),
                    json!({ "type": "string", "maxLength": 4096 }),
                );
                props.insert(
                    "bodyReplace".into(),
                    json!({ "type": "string", "maxLength": 65536 }),
                );
                required.extend([
                    "phase",
                    "headerOps",
                    "statusCode",
                    "bodyFind",
                    "bodyReplace",
                ]);
            }
            Self::Block => {
                props.insert(
                    "action".into(),
                    json!({ "type": "string", "enum": ["respond", "close"] }),
                );
                props.insert(
                    "statusCode".into(),
                    json!({ "type": "integer", "minimum": 400, "maximum": 599 }),
                );
                props.insert(
                    "body".into(),
                    json!({ "type": "string", "maxLength": 4096 }),
                );
                required.extend(["action", "statusCode", "body"]);
            }
        }

        json!({
            "type": "object",
            "properties": props,
            "required": required,
        })
    }
}

/// Register the 19 Map Remote, Rewrite, Block, and traffic-rule group tools on `registry`.
pub fn register_traffic_rule_tools(registry: &mut ToolRegistry) {
    let traffic_approval = traffic_approval_sentence();

    for kind in [
        TrafficKind::MapRemote,
        TrafficKind::Rewrite,
        TrafficKind::Block,
    ] {
        let label = kind.label();
        let name = kind.tool_prefix();
        let desc = kind.description();

        // list_<name>_rules
        registry.register(
            ToolDefinition {
                name: format!("list_{name}_rules"),
                description: format!(
                    "List {label} rules in matching order (paginated summaries; headerOps and \
                     bodies counted, use get_{name}_rule for full detail)."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "offset": { "type": "integer", "minimum": 0, "default": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 25 },
                        "group": { "type": "string", "maxLength": 64 }
                    }
                }),
                annotations: ToolAnnotations::read_only(),
            },
            Arc::new(move |ctx, args, _extra| {
                Box::pin(async move {
                    let obj = tools::req_object(&args)?;
                    let offset = tools::parse_offset(obj.get("offset"))?;
                    let limit = tools::parse_limit(obj.get("limit"))?;
                    let group = tools::opt_str(obj.get("group"), "group", 0, 64, false)?;

                    let (revision, summaries) = {
                        let st = ctx.state.lock();
                        let rev = st.traffic_tools_revision;
                        let list = summarize_rules(&st.traffic_tools, kind, group.as_deref())?;
                        (rev, list)
                    };
                    let paged = tools::page_values(&summaries, offset, limit)?;
                    Ok(json!({
                        "revision": revision,
                        "rules": paged.items,
                        "offset": paged.offset,
                        "total": paged.total,
                        "nextOffset": paged.next_offset,
                    }))
                })
            }),
        );

        // get_<name>_rule
        registry.register(
            ToolDefinition {
                name: format!("get_{name}_rule"),
                description: format!("Read one {label} rule as paginated JSON text."),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "ruleId": { "type": "string", "minLength": 1, "maxLength": 256 },
                        "offset": { "type": "integer", "minimum": 0, "default": 0 },
                        "maxChars": {
                            "type": "integer",
                            "minimum": 256,
                            "maximum": 32768,
                            "default": 8192
                        }
                    },
                    "required": ["ruleId"]
                }),
                annotations: ToolAnnotations::read_only(),
            },
            Arc::new(move |ctx, args, _extra| {
                Box::pin(async move {
                    let obj = tools::req_object(&args)?;
                    let rule_id = tools::parse_req_str(obj.get("ruleId"), "ruleId", 1, 256, false)?;
                    let offset = tools::parse_offset(obj.get("offset"))?;
                    let max_chars = tools::parse_max_chars(obj.get("maxChars"))?;

                    let (revision, rule_json) = {
                        let st = ctx.state.lock();
                        let rev = st.traffic_tools_revision;
                        let found = find_rule_json(&st.traffic_tools, kind, &rule_id)?;
                        (rev, found)
                    };
                    let Some(rule_val) = rule_json else {
                        return Err(ToolDispatchError::ToolError(format!(
                            "{label} rule not found"
                        )));
                    };
                    let text = serde_json::to_string(&rule_val)?;
                    let mut out = tools::text_page(&text, offset, max_chars);
                    out.insert("revision".to_string(), json!(revision));
                    Ok(Value::Object(out))
                })
            }),
        );

        // upsert_<name>_rule
        let upsert_desc = if kind.requires_approval_note() {
            format!(
                "Create or replace a {label} rule. {desc} Rules apply top to bottom and only \
                 while capture is not paused. HTTP validators are authoritative. \
                 {traffic_approval}"
            )
        } else {
            format!(
                "Create or replace a {label} rule. {desc} Rules apply top to bottom and only \
                 while capture is not paused. HTTP validators are authoritative."
            )
        };
        registry.register(
            ToolDefinition {
                name: format!("upsert_{name}_rule"),
                description: upsert_desc,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "rule": kind.rule_schema()
                    },
                    "required": ["rule"]
                }),
                annotations: ToolAnnotations::destructive(),
            },
            Arc::new(move |ctx, args, _extra| {
                Box::pin(async move {
                    let obj = tools::req_object(&args)?;
                    let rule_val = obj
                        .get("rule")
                        .ok_or_else(|| ToolDispatchError::invalid_params("Missing rule"))?;
                    let parsed = parse_rule_input(kind, rule_val)?;
                    let rule_id = parsed.id().to_string();

                    let revision = tools::update_traffic_tools(&ctx, |cfg| {
                        upsert_parsed_rule(cfg, parsed.clone());
                        Ok(())
                    })
                    .await?;
                    Ok(json!({ "saved": true, "id": rule_id, "revision": revision }))
                })
            }),
        );

        // set_<name>_rule_enabled
        let toggle_desc = if kind.requires_approval_note() {
            format!("Enable or disable one {label} rule. {traffic_approval}")
        } else {
            format!("Enable or disable one {label} rule.")
        };
        registry.register(
            ToolDefinition {
                name: format!("set_{name}_rule_enabled"),
                description: toggle_desc,
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "ruleId": { "type": "string", "minLength": 1, "maxLength": 256 },
                        "enabled": { "type": "boolean" }
                    },
                    "required": ["ruleId", "enabled"]
                }),
                annotations: ToolAnnotations::destructive(),
            },
            Arc::new(move |ctx, args, _extra| {
                Box::pin(async move {
                    let obj = tools::req_object(&args)?;
                    let rule_id = tools::parse_req_str(obj.get("ruleId"), "ruleId", 1, 256, false)?;
                    let enabled = tools::parse_bool(obj.get("enabled"), "enabled")?;

                    let revision = tools::update_traffic_tools(&ctx, |cfg| {
                        if !set_rule_enabled(cfg, kind, &rule_id, enabled) {
                            return Err(ToolDispatchError::ToolError(format!(
                                "{label} rule not found"
                            )));
                        }
                        Ok(())
                    })
                    .await?;
                    Ok(json!({
                        "saved": true,
                        "id": rule_id,
                        "enabled": enabled,
                        "revision": revision,
                    }))
                })
            }),
        );

        // delete_<name>_rule
        registry.register(
            ToolDefinition {
                name: format!("delete_{name}_rule"),
                description: format!("Delete one {label} rule."),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "ruleId": { "type": "string", "minLength": 1, "maxLength": 256 }
                    },
                    "required": ["ruleId"]
                }),
                annotations: ToolAnnotations::destructive(),
            },
            Arc::new(move |ctx, args, _extra| {
                Box::pin(async move {
                    let obj = tools::req_object(&args)?;
                    let rule_id = tools::parse_req_str(obj.get("ruleId"), "ruleId", 1, 256, false)?;

                    let revision = tools::update_traffic_tools(&ctx, |cfg| {
                        if !delete_rule_by_id(cfg, kind, &rule_id) {
                            return Err(ToolDispatchError::ToolError(format!(
                                "{label} rule not found"
                            )));
                        }
                        Ok(())
                    })
                    .await?;
                    Ok(json!({ "deleted": rule_id, "revision": revision }))
                })
            }),
        );

        // reorder_<name>_rules
        registry.register(
            ToolDefinition {
                name: format!("reorder_{name}_rules"),
                description: format!(
                    "Set {label} matching order using every existing rule ID exactly once."
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "ruleIds": {
                            "type": "array",
                            "maxItems": 100,
                            "items": { "type": "string", "minLength": 1, "maxLength": 256 }
                        }
                    },
                    "required": ["ruleIds"]
                }),
                annotations: ToolAnnotations::destructive(),
            },
            Arc::new(move |ctx, args, _extra| {
                Box::pin(async move {
                    let obj = tools::req_object(&args)?;
                    let arr = obj
                        .get("ruleIds")
                        .and_then(Value::as_array)
                        .ok_or_else(|| {
                            ToolDispatchError::invalid_params("ruleIds must be an array")
                        })?;
                    if arr.len() > 100 {
                        return Err(ToolDispatchError::invalid_params("ruleIds exceeds max 100"));
                    }
                    let mut rule_ids = Vec::with_capacity(arr.len());
                    for item in arr {
                        rule_ids.push(tools::parse_req_str(
                            Some(item),
                            "ruleIds[]",
                            1,
                            256,
                            false,
                        )?);
                    }

                    let revision = tools::update_traffic_tools(&ctx, |cfg| {
                        reorder_rules_by_ids(cfg, kind, &rule_ids)
                    })
                    .await?;
                    Ok(json!({ "saved": true, "revision": revision }))
                })
            }),
        );
    }

    // set_traffic_rule_group_enabled
    registry.register(
        ToolDefinition {
            name: "set_traffic_rule_group_enabled".to_string(),
            description: format!(
                "Enable or disable every Map Remote, Rewrite and Block rule whose group label \
                 matches (an environment profile such as \"Staging\"). Use an empty group for \
                 unlabelled rules. Map Local rules are not affected. {traffic_approval}"
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "group": { "type": "string", "maxLength": 64 },
                    "enabled": { "type": "boolean" },
                    "types": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 3,
                        "default": ["map-remote", "rewrite", "block"],
                        "items": { "type": "string", "enum": ["map-remote", "rewrite", "block"] }
                    }
                },
                "required": ["group", "enabled"]
            }),
            annotations: ToolAnnotations::destructive(),
        },
        Arc::new(|ctx, args, _extra| {
            Box::pin(async move {
                let obj = tools::req_object(&args)?;
                let group = tools::parse_req_str(obj.get("group"), "group", 0, 64, false)?;
                let enabled = tools::parse_bool(obj.get("enabled"), "enabled")?;
                let types: Vec<String> = match obj.get("types") {
                    None => vec!["map-remote".into(), "rewrite".into(), "block".into()],
                    Some(val) => {
                        let arr = val.as_array().ok_or_else(|| {
                            ToolDispatchError::invalid_params("types must be array")
                        })?;
                        if arr.is_empty() || arr.len() > 3 {
                            return Err(ToolDispatchError::invalid_params(
                                "types must have 1..3 items",
                            ));
                        }
                        let mut out = Vec::with_capacity(arr.len());
                        for item in arr {
                            let s = item
                                .as_str()
                                .ok_or_else(|| ToolDispatchError::invalid_params("Invalid type"))?;
                            if !matches!(s, "map-remote" | "rewrite" | "block") {
                                return Err(ToolDispatchError::invalid_params(
                                    "Invalid traffic rule type",
                                ));
                            }
                            out.push(s.to_string());
                        }
                        out
                    }
                };

                let mut changed = 0usize;
                let revision = tools::update_traffic_tools(&ctx, |cfg| {
                    changed = 0;
                    if types.iter().any(|t| t == "map-remote") {
                        for r in &mut cfg.map_remote_rules {
                            if r.group.as_deref().unwrap_or("") == group && r.enabled != enabled {
                                r.enabled = enabled;
                                changed += 1;
                            }
                        }
                    }
                    if types.iter().any(|t| t == "rewrite") {
                        for r in &mut cfg.rewrite_rules {
                            if r.group.as_deref().unwrap_or("") == group && r.enabled != enabled {
                                r.enabled = enabled;
                                changed += 1;
                            }
                        }
                    }
                    if types.iter().any(|t| t == "block") {
                        for r in &mut cfg.block_rules {
                            if r.group.as_deref().unwrap_or("") == group && r.enabled != enabled {
                                r.enabled = enabled;
                                changed += 1;
                            }
                        }
                    }
                    Ok(())
                })
                .await?;
                Ok(json!({
                    "saved": true,
                    "group": group,
                    "enabled": enabled,
                    "changed": changed,
                    "revision": revision,
                }))
            })
        }),
    );
}

#[derive(Clone)]
enum ParsedTrafficRule {
    MapRemote(MapRemoteRule),
    Rewrite(RewriteRule),
    Block(BlockRule),
}

impl ParsedTrafficRule {
    fn id(&self) -> &str {
        match self {
            Self::MapRemote(r) => &r.id,
            Self::Rewrite(r) => &r.id,
            Self::Block(r) => &r.id,
        }
    }
}

fn parse_header_ops(val: Option<&Value>) -> Result<Vec<HeaderOp>, ToolDispatchError> {
    let arr = val
        .and_then(Value::as_array)
        .ok_or_else(|| ToolDispatchError::invalid_params("headerOps must be an array"))?;
    if arr.len() > 50 {
        return Err(ToolDispatchError::invalid_params("headerOps max 50 items"));
    }
    let mut ops = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| ToolDispatchError::invalid_params("headerOp must be object"))?;
        let op = tools::parse_req_str(obj.get("op"), "op", 1, 16, false)?;
        if !matches!(op.as_str(), "set" | "remove") {
            return Err(ToolDispatchError::invalid_params(
                "headerOp.op must be set or remove",
            ));
        }
        let name = tools::parse_req_str(obj.get("name"), "name", 1, 256, false)?;
        let value = tools::opt_str(obj.get("value"), "value", 0, 8192, false)?;
        ops.push(HeaderOp { op, name, value });
    }
    Ok(ops)
}

fn parse_rule_input(
    kind: TrafficKind,
    val: &Value,
) -> Result<ParsedTrafficRule, ToolDispatchError> {
    let obj = val
        .as_object()
        .ok_or_else(|| ToolDispatchError::invalid_params("rule must be object"))?;
    let id = tools::parse_req_str(obj.get("id"), "id", 1, 256, false)?;
    let name = tools::parse_req_str(obj.get("name"), "name", 1, 256, false)?;
    let enabled = tools::parse_bool(obj.get("enabled"), "enabled")?;
    let pattern = tools::parse_req_str(obj.get("pattern"), "pattern", 1, 4096, false)?;
    let method = tools::parse_req_str(obj.get("method"), "method", 1, 64, false)?;
    let group = tools::opt_str(obj.get("group"), "group", 0, 64, false)?;

    match kind {
        TrafficKind::MapRemote => {
            tools::reject_unknown_fields(
                obj,
                &[
                    "id",
                    "name",
                    "enabled",
                    "pattern",
                    "method",
                    "group",
                    "scheme",
                    "host",
                    "port",
                    "pathFrom",
                    "pathTo",
                    "keepHost",
                    "headerOps",
                ],
            )?;
            let scheme = tools::parse_req_str(obj.get("scheme"), "scheme", 1, 16, false)?;
            if !matches!(scheme.as_str(), "http" | "https") {
                return Err(ToolDispatchError::invalid_params(
                    "scheme must be http or https",
                ));
            }
            let host = tools::parse_req_str(obj.get("host"), "host", 1, 253, false)?;
            let port = tools::parse_int(obj.get("port"), "port", 0, 65535)? as u16;
            let path_from = tools::parse_req_str(obj.get("pathFrom"), "pathFrom", 0, 2048, false)?;
            let path_to = tools::parse_req_str(obj.get("pathTo"), "pathTo", 0, 2048, false)?;
            let keep_host = tools::parse_bool(obj.get("keepHost"), "keepHost")?;
            let header_ops = parse_header_ops(obj.get("headerOps"))?;
            Ok(ParsedTrafficRule::MapRemote(MapRemoteRule {
                id,
                name,
                enabled,
                method,
                pattern,
                group,
                scheme,
                host,
                port: Some(port),
                path_from: Some(path_from),
                path_to: Some(path_to),
                keep_host: Some(keep_host),
                header_ops: Some(header_ops),
            }))
        }
        TrafficKind::Rewrite => {
            tools::reject_unknown_fields(
                obj,
                &[
                    "id",
                    "name",
                    "enabled",
                    "pattern",
                    "method",
                    "group",
                    "phase",
                    "headerOps",
                    "statusCode",
                    "bodyFind",
                    "bodyReplace",
                ],
            )?;
            let phase = tools::parse_req_str(obj.get("phase"), "phase", 1, 16, false)?;
            if !matches!(phase.as_str(), "request" | "response") {
                return Err(ToolDispatchError::invalid_params(
                    "phase must be request or response",
                ));
            }
            let header_ops = parse_header_ops(obj.get("headerOps"))?;
            let status_code = tools::parse_int(obj.get("statusCode"), "statusCode", 0, 599)? as u16;
            let body_find = tools::parse_req_str(obj.get("bodyFind"), "bodyFind", 0, 4096, false)?;
            let body_replace =
                tools::parse_req_str(obj.get("bodyReplace"), "bodyReplace", 0, 65536, false)?;
            Ok(ParsedTrafficRule::Rewrite(RewriteRule {
                id,
                name,
                enabled,
                method,
                pattern,
                group,
                phase,
                header_ops: Some(header_ops),
                status_code: Some(status_code),
                body_find: Some(body_find),
                body_replace: Some(body_replace),
            }))
        }
        TrafficKind::Block => {
            tools::reject_unknown_fields(
                obj,
                &[
                    "id",
                    "name",
                    "enabled",
                    "pattern",
                    "method",
                    "group",
                    "action",
                    "statusCode",
                    "body",
                ],
            )?;
            let action = tools::parse_req_str(obj.get("action"), "action", 1, 16, false)?;
            if !matches!(action.as_str(), "respond" | "close") {
                return Err(ToolDispatchError::invalid_params(
                    "action must be respond or close",
                ));
            }
            let status_code =
                tools::parse_int(obj.get("statusCode"), "statusCode", 400, 599)? as u16;
            let body = tools::parse_req_str(obj.get("body"), "body", 0, 4096, false)?;
            Ok(ParsedTrafficRule::Block(BlockRule {
                id,
                name,
                enabled,
                method,
                pattern,
                group,
                action,
                status_code,
                body: Some(body),
            }))
        }
    }
}

fn summarize_rules(
    cfg: &TrafficRulesConfig,
    kind: TrafficKind,
    group_filter: Option<&str>,
) -> Result<Vec<Value>, ToolDispatchError> {
    let raw_list: Vec<Value> = match kind {
        TrafficKind::MapRemote => cfg
            .map_remote_rules
            .iter()
            .filter(|r| group_filter.is_none_or(|g| r.group.as_deref().unwrap_or("") == g))
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?,
        TrafficKind::Rewrite => cfg
            .rewrite_rules
            .iter()
            .filter(|r| group_filter.is_none_or(|g| r.group.as_deref().unwrap_or("") == g))
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?,
        TrafficKind::Block => cfg
            .block_rules
            .iter()
            .filter(|r| group_filter.is_none_or(|g| r.group.as_deref().unwrap_or("") == g))
            .map(serde_json::to_value)
            .collect::<Result<Vec<_>, _>>()?,
    };

    let mut out = Vec::with_capacity(raw_list.len());
    for val in raw_list {
        let mut obj = val
            .as_object()
            .cloned()
            .ok_or_else(|| ToolDispatchError::tool_error("Invalid rule object"))?;
        let ops_len = obj
            .remove("headerOps")
            .and_then(|v| v.as_array().map(|a| a.len()))
            .unwrap_or(0);
        let body_find = obj
            .remove("bodyFind")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let body_replace = obj
            .remove("bodyReplace")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let body = obj
            .remove("body")
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();

        obj.insert("headerOpsCount".into(), json!(ops_len));
        if !body_find.is_empty() || !body_replace.is_empty() {
            obj.insert(
                "bodyFindChars".into(),
                json!(body_find.encode_utf16().count()),
            );
            obj.insert(
                "bodyReplaceChars".into(),
                json!(body_replace.encode_utf16().count()),
            );
        }
        if !body.is_empty() {
            obj.insert("bodyChars".into(), json!(body.encode_utf16().count()));
        }
        out.push(Value::Object(obj));
    }
    Ok(out)
}

fn find_rule_json(
    cfg: &TrafficRulesConfig,
    kind: TrafficKind,
    rule_id: &str,
) -> Result<Option<Value>, ToolDispatchError> {
    Ok(match kind {
        TrafficKind::MapRemote => cfg
            .map_remote_rules
            .iter()
            .find(|r| r.id == rule_id)
            .map(serde_json::to_value)
            .transpose()?,
        TrafficKind::Rewrite => cfg
            .rewrite_rules
            .iter()
            .find(|r| r.id == rule_id)
            .map(serde_json::to_value)
            .transpose()?,
        TrafficKind::Block => cfg
            .block_rules
            .iter()
            .find(|r| r.id == rule_id)
            .map(serde_json::to_value)
            .transpose()?,
    })
}

fn upsert_parsed_rule(cfg: &mut TrafficRulesConfig, parsed: ParsedTrafficRule) {
    match parsed {
        ParsedTrafficRule::MapRemote(rule) => {
            if let Some(slot) = cfg.map_remote_rules.iter_mut().find(|r| r.id == rule.id) {
                *slot = rule;
            } else {
                cfg.map_remote_rules.push(rule);
            }
        }
        ParsedTrafficRule::Rewrite(rule) => {
            if let Some(slot) = cfg.rewrite_rules.iter_mut().find(|r| r.id == rule.id) {
                *slot = rule;
            } else {
                cfg.rewrite_rules.push(rule);
            }
        }
        ParsedTrafficRule::Block(rule) => {
            if let Some(slot) = cfg.block_rules.iter_mut().find(|r| r.id == rule.id) {
                *slot = rule;
            } else {
                cfg.block_rules.push(rule);
            }
        }
    }
}

fn set_rule_enabled(
    cfg: &mut TrafficRulesConfig,
    kind: TrafficKind,
    rule_id: &str,
    enabled: bool,
) -> bool {
    match kind {
        TrafficKind::MapRemote => {
            let Some(rule) = cfg.map_remote_rules.iter_mut().find(|r| r.id == rule_id) else {
                return false;
            };
            rule.enabled = enabled;
            true
        }
        TrafficKind::Rewrite => {
            let Some(rule) = cfg.rewrite_rules.iter_mut().find(|r| r.id == rule_id) else {
                return false;
            };
            rule.enabled = enabled;
            true
        }
        TrafficKind::Block => {
            let Some(rule) = cfg.block_rules.iter_mut().find(|r| r.id == rule_id) else {
                return false;
            };
            rule.enabled = enabled;
            true
        }
    }
}

fn delete_rule_by_id(cfg: &mut TrafficRulesConfig, kind: TrafficKind, rule_id: &str) -> bool {
    match kind {
        TrafficKind::MapRemote => {
            let before = cfg.map_remote_rules.len();
            cfg.map_remote_rules.retain(|r| r.id != rule_id);
            cfg.map_remote_rules.len() != before
        }
        TrafficKind::Rewrite => {
            let before = cfg.rewrite_rules.len();
            cfg.rewrite_rules.retain(|r| r.id != rule_id);
            cfg.rewrite_rules.len() != before
        }
        TrafficKind::Block => {
            let before = cfg.block_rules.len();
            cfg.block_rules.retain(|r| r.id != rule_id);
            cfg.block_rules.len() != before
        }
    }
}

fn reorder_rules_by_ids(
    cfg: &mut TrafficRulesConfig,
    kind: TrafficKind,
    rule_ids: &[String],
) -> Result<(), ToolDispatchError> {
    let label = kind.label();
    match kind {
        TrafficKind::MapRemote => {
            tools::reorder_by_ids(&mut cfg.map_remote_rules, rule_ids, |r| &r.id, label)
        }
        TrafficKind::Rewrite => {
            tools::reorder_by_ids(&mut cfg.rewrite_rules, rule_ids, |r| &r.id, label)
        }
        TrafficKind::Block => {
            tools::reorder_by_ids(&mut cfg.block_rules, rule_ids, |r| &r.id, label)
        }
    }
}
