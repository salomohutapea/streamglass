//! Device logs, app storage, view inspection, activity and simulation for agents.

use serde_json::{Map, Value, json};
use streamglass_platform::device_control::{
    ContentSize, Coordinate, DeviceAction, EmulatorNetwork, LogLevel, LogQuery, MAX_ROUTE_POINTS,
    StoragePath,
};

use crate::approvals::{ApprovalInput, ApprovalKind};
use crate::device_tools::{allow_device_reading, bundle_id, device_id, handler, hub, run, schema};
use crate::tools::{
    ToolAnnotations, ToolDefinition, ToolDispatchError, ToolRegistry, opt_str, parse_bool,
    parse_int, parse_number, reject_unknown_fields, req_object,
};
use crate::traffic_tools::APPROVAL_SENTENCE;
use crate::{approval_text, device_tools::DEVICE_ID_SCHEMA};

/// Number of tools [`register_device_feature_tools`] adds.
pub const DEVICE_FEATURE_TOOL_COUNT: usize = 7;

const MAX_TEXT_FIELD: usize = 200;

fn level(value: Option<&Value>) -> Result<LogLevel, ToolDispatchError> {
    match value {
        None => Ok(LogLevel::Debug),
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|_| ToolDispatchError::invalid_params("minLevel is not a log level")),
    }
}

fn storage_path(obj: &Map<String, Value>) -> Result<StoragePath, ToolDispatchError> {
    let raw = opt_str(obj.get("path"), "path", 0, 1024, true)?.unwrap_or_default();
    StoragePath::parse(&raw).map_err(|e| ToolDispatchError::InvalidParams(e.to_string()))
}

fn coordinate(value: &Value, field: &str) -> Result<Coordinate, ToolDispatchError> {
    let obj = value
        .as_object()
        .ok_or_else(|| ToolDispatchError::InvalidParams(format!("{field} must be an object")))?;
    reject_unknown_fields(obj, &["latitude", "longitude"])?;
    Ok(Coordinate {
        latitude: parse_number(obj.get("latitude"), "latitude", -90.0, 90.0)?,
        longitude: parse_number(obj.get("longitude"), "longitude", -180.0, 180.0)?,
    })
}

fn enum_values<T: serde::Serialize>(all: &[T]) -> Vec<Value> {
    all.iter()
        .filter_map(|v| serde_json::to_value(v).ok())
        .collect()
}

fn parse_enum<T: serde::de::DeserializeOwned>(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<T>, ToolDispatchError> {
    value
        .map(|v| {
            serde_json::from_value(v.clone())
                .map_err(|_| ToolDispatchError::InvalidParams(format!("Unknown {field}")))
        })
        .transpose()
}

pub(crate) fn register_device_feature_tools(reg: &mut ToolRegistry) {
    reg.register(
        ToolDefinition {
            name: "read_device_logs".into(),
            description: concat!(
                "Read recent log lines from a booted device (os_log on iOS simulators, logcat ",
                "on Android). Pass bundleId to keep only that app's lines, minLevel to skip ",
                "chatter and the returned cursor as after to get only newer lines. The first ",
                "read from each device asks the user to allow it.",
            )
            .into(),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "bundleId": { "type": "string", "minLength": 1, "maxLength": 255 },
                    "minLevel": { "type": "string", "enum": enum_values(&LogLevel::ALL) },
                    "text": { "type": "string", "maxLength": MAX_TEXT_FIELD },
                    "after": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000 }
                }),
                &["deviceId"],
            ),
            annotations: ToolAnnotations::read_only(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(
                obj,
                &["deviceId", "bundleId", "minLevel", "text", "after", "limit"],
            )?;
            let id = device_id(obj)?;
            let query = LogQuery {
                after: match obj.get("after") {
                    Some(v) => Some(parse_int(Some(v), "after", 0, i64::MAX)? as u64),
                    None => None,
                },
                limit: match obj.get("limit") {
                    Some(v) => parse_int(Some(v), "limit", 1, 1000)? as usize,
                    None => 200,
                },
                min_level: level(obj.get("minLevel"))?,
                bundle_id: match obj.get("bundleId") {
                    Some(_) => Some(bundle_id(obj)?),
                    None => None,
                },
                text: opt_str(obj.get("text"), "text", 0, MAX_TEXT_FIELD, true)?,
            };
            hub(&ctx)?;
            allow_device_reading(&ctx, &id).await?;
            Ok(serde_json::to_value(hub(&ctx)?.logs(&id, &query).await?)?)
        }),
    );

    reg.register(
        ToolDefinition {
            name: "list_app_files".into(),
            description: concat!(
                "List a folder in an app's data on a booted device: name, size, modified time ",
                "and whether it is a folder. path is relative to the app's data folder; leave ",
                "it out for the top. Android only allows this for debug builds. The first ",
                "read from each device asks the user to allow it.",
            )
            .into(),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "bundleId": { "type": "string", "minLength": 1, "maxLength": 255 },
                    "path": { "type": "string", "maxLength": 1024 }
                }),
                &["deviceId", "bundleId"],
            ),
            annotations: ToolAnnotations::read_only(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "bundleId", "path"])?;
            let id = device_id(obj)?;
            let bundle = bundle_id(obj)?;
            let path = storage_path(obj)?;
            hub(&ctx)?;
            allow_device_reading(&ctx, &id).await?;
            Ok(serde_json::to_value(
                hub(&ctx)?.list_files(&id, &bundle, &path).await?,
            )?)
        }),
    );

    reg.register(
        ToolDefinition {
            name: "read_app_file".into(),
            description: format!(
                "Read one file from an app's data on a booted device as a preview: text, \
                 formatted JSON or property list, SharedPreferences entries, or SQLite tables \
                 with their first rows. Images return a local file path. {APPROVAL_SENTENCE}"
            ),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "bundleId": { "type": "string", "minLength": 1, "maxLength": 255 },
                    "path": { "type": "string", "minLength": 1, "maxLength": 1024 }
                }),
                &["deviceId", "bundleId", "path"],
            ),
            annotations: ToolAnnotations::read_only(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "bundleId", "path"])?;
            let id = device_id(obj)?;
            let bundle = bundle_id(obj)?;
            let path = storage_path(obj)?;
            if path.is_root() {
                return Err(ToolDispatchError::invalid_params("path must name a file"));
            }
            let hub = hub(&ctx)?;
            let catalog = hub.catalog().await;
            let device = catalog
                .device(&id)
                .ok_or_else(|| ToolDispatchError::tool_error(format!("No device with id {id}")))?;
            let name = approval_text::prompt_name(&device.name);
            ctx.approve(ApprovalInput {
                kind: ApprovalKind::Device,
                title: format!("Read {} from {bundle}", path.name()),
                detail: vec![
                    format!("Device: {name}"),
                    format!("App: {bundle}"),
                    format!("File: {}", path.as_str()),
                    "The agent will see what the file holds.".to_string(),
                ],
                source: None,
            })
            .await?;
            Ok(serde_json::to_value(
                hub.read_file(&id, &bundle, &path).await?,
            )?)
        }),
    );

    reg.register(
        ToolDefinition {
            name: "get_view_hierarchy".into(),
            description: concat!(
                "Read the views on a booted device's screen as a tree (role, label, value, ",
                "identifier, frame) with an accessibility audit listing unlabelled controls and ",
                "touch targets that are too small. iOS needs Streamglass allowed under ",
                "Accessibility in System Settings. The first read from each device asks the ",
                "user to allow it.",
            )
            .into(),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "issuesOnly": { "type": "boolean" }
                }),
                &["deviceId"],
            ),
            annotations: ToolAnnotations::read_only(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "issuesOnly"])?;
            let id = device_id(obj)?;
            let issues_only = match obj.get("issuesOnly") {
                Some(v) => parse_bool(Some(v), "issuesOnly")?,
                None => false,
            };
            hub(&ctx)?;
            allow_device_reading(&ctx, &id).await?;
            let tree = hub(&ctx)?.view_tree(&id).await?;
            if issues_only {
                return Ok(json!({ "issues": tree.issues, "note": tree.note }));
            }
            Ok(serde_json::to_value(tree)?)
        }),
    );

    reg.register(
        ToolDefinition {
            name: "list_device_activity".into(),
            description: concat!(
                "List recent device actions taken in Streamglass (screenshots, links, ",
                "permission changes and so on), newest first, with whether each worked.",
            )
            .into(),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500 }
                }),
                &[],
            ),
            annotations: ToolAnnotations::read_only(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "limit"])?;
            let id = match obj.get("deviceId") {
                Some(_) => Some(device_id(obj)?),
                None => None,
            };
            let limit = match obj.get("limit") {
                Some(v) => parse_int(Some(v), "limit", 1, 500)? as usize,
                None => 100,
            };
            Ok(serde_json::to_value(
                hub(&ctx)?.activity(id.as_deref(), limit)?,
            )?)
        }),
    );

    reg.register(
        ToolDefinition {
            name: "set_device_location".into(),
            description: format!(
                "Simulate where a booted device is. mode set needs latitude and longitude; \
                 clear goes back to the default (iOS only); route moves along 2 to \
                 {MAX_ROUTE_POINTS} waypoints at speedKmh (iOS only). Android emulators support \
                 set; USB devices support none."
            ),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "mode": { "type": "string", "enum": ["set", "clear", "route"] },
                    "latitude": { "type": "number", "minimum": -90, "maximum": 90 },
                    "longitude": { "type": "number", "minimum": -180, "maximum": 180 },
                    "waypoints": {
                        "type": "array", "minItems": 2, "maxItems": MAX_ROUTE_POINTS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "latitude": { "type": "number" },
                                "longitude": { "type": "number" }
                            },
                            "required": ["latitude", "longitude"],
                            "additionalProperties": false
                        }
                    },
                    "speedKmh": { "type": "number", "minimum": 1, "maximum": 500 }
                }),
                &["deviceId", "mode"],
            ),
            annotations: ToolAnnotations::write(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(
                obj,
                &[
                    "deviceId",
                    "mode",
                    "latitude",
                    "longitude",
                    "waypoints",
                    "speedKmh",
                ],
            )?;
            let id = device_id(obj)?;
            let action = match obj.get("mode").and_then(Value::as_str) {
                Some("set") => DeviceAction::SetLocation {
                    latitude: parse_number(obj.get("latitude"), "latitude", -90.0, 90.0)?,
                    longitude: parse_number(obj.get("longitude"), "longitude", -180.0, 180.0)?,
                },
                Some("clear") => DeviceAction::ClearLocation,
                Some("route") => {
                    let points =
                        obj.get("waypoints")
                            .and_then(Value::as_array)
                            .ok_or_else(|| {
                                ToolDispatchError::invalid_params("waypoints must be a list")
                            })?;
                    DeviceAction::StartRoute {
                        waypoints: points
                            .iter()
                            .map(|p| coordinate(p, "waypoint"))
                            .collect::<Result<_, _>>()?,
                        speed_kmh: match obj.get("speedKmh") {
                            Some(v) => parse_number(Some(v), "speedKmh", 1.0, 500.0)?,
                            None => 40.0,
                        },
                    }
                }
                _ => {
                    return Err(ToolDispatchError::invalid_params(
                        "mode must be set, clear or route",
                    ));
                }
            };
            run(&ctx, &id, action, false, None).await
        }),
    );

    reg.register(
        ToolDefinition {
            name: "set_device_conditions".into(),
            description: concat!(
                "Change accessibility and connectivity on a booted device: contentSize (text ",
                "size), highContrast, airplaneMode (Android) and emulatorNetwork (cellular speed ",
                "on Android emulators). Pass at least one.",
            )
            .into(),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "contentSize": { "type": "string", "enum": enum_values(&ContentSize::ALL) },
                    "highContrast": { "type": "boolean" },
                    "airplaneMode": { "type": "boolean" },
                    "emulatorNetwork": { "type": "string", "enum": enum_values(&EmulatorNetwork::ALL) }
                }),
                &["deviceId"],
            ),
            annotations: ToolAnnotations::write(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(
                obj,
                &["deviceId", "contentSize", "highContrast", "airplaneMode", "emulatorNetwork"],
            )?;
            let id = device_id(obj)?;
            let mut actions = Vec::new();
            if let Some(size) = parse_enum::<ContentSize>(obj.get("contentSize"), "contentSize")? {
                actions.push(DeviceAction::SetContentSize { size });
            }
            if let Some(v) = obj.get("highContrast") {
                actions.push(DeviceAction::SetHighContrast {
                    enabled: parse_bool(Some(v), "highContrast")?,
                });
            }
            if let Some(v) = obj.get("airplaneMode") {
                actions.push(DeviceAction::SetAirplaneMode {
                    enabled: parse_bool(Some(v), "airplaneMode")?,
                });
            }
            if let Some(network) =
                parse_enum::<EmulatorNetwork>(obj.get("emulatorNetwork"), "emulatorNetwork")?
            {
                actions.push(DeviceAction::SetEmulatorNetwork { network });
            }
            if actions.is_empty() {
                return Err(ToolDispatchError::invalid_params(
                    "Pass contentSize, highContrast, airplaneMode or emulatorNetwork",
                ));
            }
            let mut results = Vec::new();
            for action in actions {
                results.push(run(&ctx, &id, action, false, None).await?);
            }
            Ok(Value::Array(results))
        }),
    );
}
