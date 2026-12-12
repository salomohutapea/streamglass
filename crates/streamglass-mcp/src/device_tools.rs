//! Device catalog and typed simulator actions for agents.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use streamglass_platform::device_control::{
    Appearance, DeviceAction, DeviceHub, PermissionChange, PermissionService,
};

use crate::approval_text;
use crate::approvals::{ApprovalInput, ApprovalKind};
use crate::tools::{
    AnnotationFlags, McpContext, ToolAnnotations, ToolDefinition, ToolDispatchError, ToolRegistry,
    parse_req_str, reject_unknown_fields, req_object,
};
use crate::traffic_tools::APPROVAL_SENTENCE;

/// Number of tools [`register_device_tools`] adds, including the feature tools.
pub const DEVICE_TOOL_COUNT: usize = 8 + crate::device_feature_tools::DEVICE_FEATURE_TOOL_COUNT;

pub(crate) const DEVICE_ID_SCHEMA: &str =
    "Device id from list_devices, e.g. ios-simulator:<UDID> or android-emulator:<AVD>.";

pub(crate) fn hub(ctx: &McpContext) -> Result<&Arc<DeviceHub>, ToolDispatchError> {
    ctx.devices
        .as_ref()
        .ok_or_else(|| ToolDispatchError::tool_error("Device control is unavailable"))
}

/// Ask once per device (until Streamglass quits) before an agent reads what is on its screen
/// or in its logs and files; later reads from the same device go straight through.
pub(crate) async fn allow_device_reading(
    ctx: &McpContext,
    device_id: &str,
) -> Result<(), ToolDispatchError> {
    if ctx.device_readers.lock().contains(device_id) {
        return Ok(());
    }
    let hub = hub(ctx)?;
    let catalog = hub.catalog().await;
    let device = catalog
        .device(device_id)
        .ok_or_else(|| ToolDispatchError::tool_error(format!("No device with id {device_id}")))?;
    let name = approval_text::prompt_name(&device.name);
    ctx.approve(ApprovalInput {
        kind: ApprovalKind::Device,
        title: format!("Let the agent read {name}"),
        detail: vec![
            format!("Device: {name}"),
            "The agent will be able to read this device's logs, the file names in its apps, \
             the text on its screen and take screenshots of it."
                .to_string(),
            "You are asked once; this stays allowed until you quit Streamglass.".to_string(),
        ],
        source: None,
    })
    .await?;
    ctx.device_readers.lock().insert(device_id.to_string());
    Ok(())
}

pub(crate) fn device_id(obj: &Map<String, Value>) -> Result<String, ToolDispatchError> {
    parse_req_str(obj.get("deviceId"), "deviceId", 3, 256, true)
}

pub(crate) fn bundle_id(obj: &Map<String, Value>) -> Result<String, ToolDispatchError> {
    parse_req_str(obj.get("bundleId"), "bundleId", 1, 255, true)
}

pub(crate) fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// Validate, ask the user when the action changes the device, then run it.
pub(crate) async fn run(
    ctx: &McpContext,
    device_id: &str,
    action: DeviceAction,
    ask: bool,
    source: Option<String>,
) -> Result<Value, ToolDispatchError> {
    action
        .validate()
        .map_err(|e| ToolDispatchError::InvalidParams(e.to_string()))?;
    let hub = hub(ctx)?;
    let catalog = hub.catalog().await;
    let device = catalog
        .device(device_id)
        .ok_or_else(|| ToolDispatchError::tool_error(format!("No device with id {device_id}")))?;
    action.check_against(device)?;
    if ask {
        let name = approval_text::prompt_name(&device.name);
        ctx.approve(ApprovalInput {
            kind: ApprovalKind::Device,
            title: format!("{} on {name}", action.label()),
            detail: action.describe(&name),
            source,
        })
        .await?;
    }
    let outcome = hub.perform(device_id, &action).await?;
    Ok(serde_json::to_value(outcome)?)
}

pub(crate) fn handler<F, Fut>(f: F) -> crate::tools::ToolHandlerFn
where
    F: Fn(McpContext, Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, ToolDispatchError>> + Send + 'static,
{
    Arc::new(move |ctx, args, _extra| Box::pin(f(ctx, args)))
}

pub(crate) fn register_device_tools(reg: &mut ToolRegistry) {
    let changing = ToolAnnotations::write();
    let opens_links = ToolAnnotations::from_flags(AnnotationFlags {
        read_only: false,
        destructive: false,
        open_world: true,
    });

    reg.register(
        ToolDefinition {
            name: "list_devices".into(),
            description: concat!(
                "List iOS simulators, Android emulators and Android devices with their id, OS ",
                "version, state (booted or shut down) and the capabilities each supports. ",
                "Shut-down devices must be booted in Streamglass before other device tools work.",
            )
            .into(),
            input_schema: schema(json!({}), &[]),
            annotations: ToolAnnotations::read_only(),
        },
        handler(|ctx, _args| async move { Ok(serde_json::to_value(hub(&ctx)?.catalog().await)?) }),
    );

    reg.register(
        ToolDefinition {
            name: "list_device_apps".into(),
            description: concat!(
                "List apps installed on a booted device with bundle id, name, version and ",
                "whether the user installed it. The app id matches traffic attribution.",
            )
            .into(),
            input_schema: schema(
                json!({ "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA } }),
                &["deviceId"],
            ),
            annotations: ToolAnnotations::read_only(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId"])?;
            let id = device_id(obj)?;
            Ok(serde_json::to_value(hub(&ctx)?.apps(&id).await?)?)
        }),
    );

    reg.register(
        ToolDefinition {
            name: "take_screenshot".into(),
            description: concat!(
                "Save a PNG screenshot of a booted device into Streamglass's device media ",
                "folder and return its file path. The first read from each device asks the ",
                "user to allow it.",
            )
            .into(),
            input_schema: schema(
                json!({ "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA } }),
                &["deviceId"],
            ),
            annotations: changing.clone(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId"])?;
            let id = device_id(obj)?;
            allow_device_reading(&ctx, &id).await?;
            run(&ctx, &id, DeviceAction::Screenshot, false, None).await
        }),
    );

    reg.register(
        ToolDefinition {
            name: "open_deep_link".into(),
            description: format!(
                "Open a deep link (myapp://...) or web link on a booted device. File, data and \
                 script links are refused. {APPROVAL_SENTENCE}"
            ),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "url": { "type": "string", "minLength": 1, "maxLength": 2048 }
                }),
                &["deviceId", "url"],
            ),
            annotations: opens_links,
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "url"])?;
            let id = device_id(obj)?;
            let url = parse_req_str(obj.get("url"), "url", 1, 2048, true)?;
            if approval_text::has_hidden_chars(&url) {
                return Err(ToolDispatchError::invalid_params(
                    "url must not contain invisible characters",
                ));
            }
            run(&ctx, &id, DeviceAction::OpenUrl { url }, true, None).await
        }),
    );

    reg.register(
        ToolDefinition {
            name: "send_push_notification".into(),
            description: format!(
                "Deliver a simulated push notification to an app on a booted device. The \
                 payload is an APNs JSON object with an \"aps\" object, at most 4 KB. On \
                 Android it is posted as a system notification from aps.alert, not delivered \
                 to the app. {APPROVAL_SENTENCE}"
            ),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "bundleId": { "type": "string", "minLength": 1, "maxLength": 255 },
                    "payload": { "type": "object" }
                }),
                &["deviceId", "bundleId", "payload"],
            ),
            annotations: changing.clone(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "bundleId", "payload"])?;
            let id = device_id(obj)?;
            let bundle_id = bundle_id(obj)?;
            let payload = obj
                .get("payload")
                .cloned()
                .ok_or_else(|| ToolDispatchError::invalid_params("Missing payload"))?;
            let source = serde_json::to_string_pretty(&payload)?;
            run(
                &ctx,
                &id,
                DeviceAction::SendPush { bundle_id, payload },
                true,
                Some(source),
            )
            .await
        }),
    );

    reg.register(
        ToolDefinition {
            name: "set_appearance".into(),
            description: "Switch a booted device between light and dark appearance.".into(),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "appearance": { "type": "string", "enum": ["light", "dark"] }
                }),
                &["deviceId", "appearance"],
            ),
            annotations: changing.clone(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "appearance"])?;
            let id = device_id(obj)?;
            let appearance = match obj.get("appearance").and_then(Value::as_str) {
                Some("light") => Appearance::Light,
                Some("dark") => Appearance::Dark,
                _ => {
                    return Err(ToolDispatchError::invalid_params(
                        "appearance must be light or dark",
                    ));
                }
            };
            run(
                &ctx,
                &id,
                DeviceAction::SetAppearance { appearance },
                false,
                None,
            )
            .await
        }),
    );

    let services: Vec<&str> = PermissionService::ALL.iter().map(|s| s.as_str()).collect();
    reg.register(
        ToolDefinition {
            name: "set_app_permission".into(),
            description: format!(
                "Grant, revoke or reset a privacy permission (photos, location, microphone and \
                 others) for an app on a booted device. Revoking may quit the app. \
                 {APPROVAL_SENTENCE}"
            ),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "bundleId": { "type": "string", "minLength": 1, "maxLength": 255 },
                    "service": { "type": "string", "enum": services },
                    "change": { "type": "string", "enum": ["grant", "revoke", "reset"] }
                }),
                &["deviceId", "bundleId", "service", "change"],
            ),
            annotations: changing,
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "bundleId", "service", "change"])?;
            let id = device_id(obj)?;
            let bundle_id = bundle_id(obj)?;
            let service = obj
                .get("service")
                .and_then(Value::as_str)
                .and_then(PermissionService::parse)
                .ok_or_else(|| ToolDispatchError::invalid_params("Unknown service"))?;
            let change = match obj.get("change").and_then(Value::as_str) {
                Some("grant") => PermissionChange::Grant,
                Some("revoke") => PermissionChange::Revoke,
                Some("reset") => PermissionChange::Reset,
                _ => {
                    return Err(ToolDispatchError::invalid_params(
                        "change must be grant, revoke or reset",
                    ));
                }
            };
            run(
                &ctx,
                &id,
                DeviceAction::SetPermission {
                    bundle_id,
                    service,
                    change,
                },
                true,
                None,
            )
            .await
        }),
    );

    reg.register(
        ToolDefinition {
            name: "clear_app_data".into(),
            description: format!(
                "Quit an app on a booted device and delete all of its data, as if freshly \
                 installed. This cannot be undone. \
                 {APPROVAL_SENTENCE}"
            ),
            input_schema: schema(
                json!({
                    "deviceId": { "type": "string", "description": DEVICE_ID_SCHEMA },
                    "bundleId": { "type": "string", "minLength": 1, "maxLength": 255 }
                }),
                &["deviceId", "bundleId"],
            ),
            annotations: ToolAnnotations::destructive(),
        },
        handler(|ctx, args| async move {
            let obj = req_object(&args)?;
            reject_unknown_fields(obj, &["deviceId", "bundleId"])?;
            let id = device_id(obj)?;
            let bundle_id = bundle_id(obj)?;
            run(
                &ctx,
                &id,
                DeviceAction::ClearAppData { bundle_id },
                true,
                None,
            )
            .await
        }),
    );

    crate::device_feature_tools::register_device_feature_tools(reg);
}
