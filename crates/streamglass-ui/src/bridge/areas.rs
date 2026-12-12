//! The bridge split by area, so each part of the UI depends only on what it uses.

use super::*;

/// Starting, quitting and the event stream.
pub trait LifecycleBridge: Send + Sync {
    /// Restore owned proxy settings before the desktop exits.
    fn prepare_quit(&self) -> BridgeResult<QuitPrepareResult> {
        Ok(QuitPrepareResult {
            remaining_proxy_targets: Vec::new(),
            errors: Vec::new(),
        })
    }
    /// Resume monitoring after the user cancels a quit attempt.
    fn resume_after_cancelled_quit(&self) -> BridgeResult<()> {
        Ok(())
    }
    /// `<userData>` directory (preferences, zoom, workspaces).
    fn data_dir(&self) -> PathBuf;
    /// Register the UI's event sink; the engine pushes [`UiEvent`]s to it.
    fn subscribe(&self, sink: UiEventSink);
    /// Full current state (`/api/state`).
    fn snapshot(&self) -> BridgeResult<EngineSnapshot>;
    fn about_info(&self) -> BridgeResult<AboutInfo>;
    fn update_status(&self, force: bool) -> BridgeResult<Option<UpdateInfo>>;
}

/// Captured traffic: reading, searching, pinning and deleting.
pub trait CaptureBridge: Send + Sync {
    /// Pause/resume (or start, when the proxy is stopped) capture and rules.
    fn toggle_capture(&self) -> BridgeResult<SettingsSnapshot>;
    fn toggle_proxy(&self) -> BridgeResult<SettingsSnapshot>;
    /// Delete unpinned captures, optionally only one device's. Returns the number removed.
    fn clear_captures(&self, device: Option<String>) -> BridgeResult<usize>;
    fn delete_records(&self, ids: Vec<String>) -> BridgeResult<usize>;
    fn pin_record(&self, id: String, pinned: bool) -> BridgeResult<()>;
    /// Add a capture to, or remove it from, the sidebar's Saved list.
    fn set_record_saved(&self, id: String, saved: bool) -> BridgeResult<()>;
    fn annotate_record(&self, id: String, annotation: CaptureAnnotation) -> BridgeResult<()>;
    /// Full record with bodies/events for the read-only inspector.
    fn get_record_detail(&self, id: String) -> BridgeResult<Option<CaptureRecord>>;
    /// Lazy-load the full decoded body text for a spilled (or in-memory) request/response body.
    fn load_full_body(&self, id: String, side: BodySide) -> BridgeResult<String>;
    /// Lazy-load the raw wire bytes for a spilled (or in-memory) request/response body.
    fn load_full_body_raw(&self, id: String, side: BodySide) -> BridgeResult<Vec<u8>>;
    /// Lazy-load all SSE events (in-memory plus any spilled NDJSON events) for a capture.
    fn load_all_events(&self, id: String) -> BridgeResult<Vec<SseEvent>>;
    fn get_record_analysis(&self, id: String) -> BridgeResult<Value>;
    fn search(&self, request: SearchRequest) -> BridgeResult<SearchResponse>;
    /// Reverse-DNS names for LAN client addresses.
    fn device_names(&self, addresses: Vec<String>) -> BridgeResult<BTreeMap<String, String>>;
}

/// Capture and proxy settings and LAN device approval.
pub trait SettingsBridge: Send + Sync {
    fn settings_update(&self, update: SettingsUpdate) -> BridgeResult<SettingsSnapshot>;
    fn settings_resolve_lan_device(&self, address: String, allow: bool) -> BridgeResult<()>;
    fn settings_forget_lan_device(&self, address: String) -> BridgeResult<()>;
}

/// Breakpoint and script rules.
pub trait RulesBridge: Send + Sync {
    fn save_rules(
        &self,
        kind: RuleKind,
        rules: Vec<Rule>,
        expected_revision: u64,
    ) -> BridgeResult<u64>;
    fn rules_import(&self, bundles: Vec<Value>) -> BridgeResult<RuleImportSummary>;
    fn rules_create_folder(&self, input: FolderMutation) -> BridgeResult<RuleFolder>;
    fn rules_update_folder(&self, id: String, input: FolderMutation) -> BridgeResult<RuleFolder>;
    fn rules_delete_folder(&self, id: String) -> BridgeResult<()>;
}

/// Traffic tools, scenarios, codecs and productivity settings.
pub trait TrafficToolsBridge: CaptureBridge + LifecycleBridge + Send + Sync {
    fn get_traffic_tools(&self) -> BridgeResult<TrafficRulesConfig>;
    fn save_traffic_tools(
        &self,
        config: TrafficRulesConfig,
        expected_revision: u64,
    ) -> BridgeResult<u64>;
    fn save_scenarios(&self, scenarios: Vec<ScenarioConfig>) -> BridgeResult<()>;
    fn get_codecs(&self) -> BridgeResult<Vec<CodecProfile>>;
    fn save_codecs(&self, codecs: Vec<CodecProfile>) -> BridgeResult<()>;
    /// Session-only codec key; never persisted.
    fn set_codec_key(&self, codec_id: String, key: String) -> BridgeResult<()>;
    /// Decode a captured record's response body using the engine's codecs and session keys.
    ///
    /// Default fallback runs `streamglass_core::decode_message` with empty session keys so
    /// keyless codecs work on mocks and existing implementors stay compatible.
    fn decode_record(&self, id: &str, codec_id: Option<&str>) -> BridgeResult<Value> {
        let record = self
            .get_record_detail(id.to_string())?
            .ok_or_else(|| BridgeError::NotFound(format!("Record {id} not found")))?;
        let response = record.response.as_ref().ok_or_else(|| {
            BridgeError::Validation("Record has no response body to decode".into())
        })?;
        let codecs = self.get_codecs()?;
        let url = response.url.as_deref().unwrap_or(&record.url);
        let decoded = streamglass_core::decode_message(
            &codecs,
            &HashMap::new(),
            None,
            url,
            response,
            codec_id,
            record.request.as_ref(),
        )
        .map_err(|e| BridgeError::Validation(e.to_string()))?;
        serde_json::to_value(decoded).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    /// Decode a paused breakpoint gate's response body using the engine's codecs and session keys.
    ///
    /// Default fallback runs `streamglass_core::decode_message` with empty session keys so
    /// keyless codecs work on mocks and existing implementors stay compatible.
    fn decode_pending_gate(&self, token: &str, codec_id: Option<&str>) -> BridgeResult<Value> {
        let snapshot = self.snapshot()?;
        let gate = snapshot
            .pending
            .iter()
            .find(|g| g.token == token)
            .ok_or_else(|| BridgeError::NotFound(format!("Pending gate {token} not found")))?;
        let response: HttpMessage = serde_json::from_value(gate.value.clone()).map_err(|e| {
            BridgeError::Validation(format!("Paused gate is not an HTTP message: {e}"))
        })?;
        let codecs = self.get_codecs()?;
        let record = self
            .get_record_detail(gate.record_id.clone())
            .ok()
            .flatten();
        let url = response
            .url
            .as_deref()
            .or(gate.url.as_deref())
            .or_else(|| record.as_ref().map(|r| r.url.as_str()))
            .unwrap_or_default();
        let decoded = streamglass_core::decode_message(
            &codecs,
            &HashMap::new(),
            None,
            url,
            &response,
            codec_id,
            record.as_ref().and_then(|r| r.request.as_ref()),
        )
        .map_err(|e| BridgeError::Validation(e.to_string()))?;
        serde_json::to_value(decoded).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn get_productivity(&self) -> BridgeResult<ProductivityConfig>;
    fn save_productivity(
        &self,
        config: ProductivityConfig,
        expected_revision: u64,
    ) -> BridgeResult<u64>;
}

/// Paused requests and approval prompts.
pub trait GatesBridge: Send + Sync {
    fn resolve_gate(&self, token: String, resolution: GateResolution) -> BridgeResult<()>;
    fn approvals(&self) -> BridgeResult<Vec<ApprovalRequest>>;
    /// Resolve an MCP approval (`AiApprovalPrompt`).
    fn approve_mcp(&self, id: String, decision: ApprovalDecision) -> BridgeResult<()>;
    /// Resolve a LAN device prompt (`LanDevicePrompt`).
    fn approve_lan(&self, address: String, decision: ApprovalDecision) -> BridgeResult<()>;
}

/// Replaying and repeating requests.
pub trait ReplayBridge: Send + Sync {
    /// Edit-and-resend (Tools > Replay). Returns the new record id.
    fn replay(&self, request: Value) -> BridgeResult<String>;
    /// Start a repeated replay job (Tools > Repeat). Returns the job id.
    fn repeat_start(&self, config: Value) -> BridgeResult<String>;
    fn repeat_cancel(&self, job_id: String) -> BridgeResult<()>;
    fn repeat_jobs(&self) -> BridgeResult<Value>;
}

/// Saved capture sessions.
pub trait SessionsBridge: Send + Sync {
    fn sessions_list(&self) -> BridgeResult<Vec<CaptureSessionMeta>>;
    fn sessions_save(&self, name: String) -> BridgeResult<CaptureSessionMeta>;
    fn sessions_get(&self, id: String) -> BridgeResult<Value>;
    fn sessions_delete(&self, id: String) -> BridgeResult<()>;
    fn sessions_import(&self, bytes: Vec<u8>) -> BridgeResult<CaptureSessionMeta>;
    fn sessions_export(&self, id: String) -> BridgeResult<ExportPayload>;
}

/// Saved workspaces.
pub trait WorkspacesBridge: Send + Sync {
    fn workspaces_list(&self) -> BridgeResult<WorkspaceList>;
    fn workspaces_save(&self, id: Option<String>, name: String) -> BridgeResult<WorkspaceList>;
    fn workspaces_load(&self, id: String) -> BridgeResult<WorkspaceList>;
    fn workspaces_rename(&self, id: String, name: String) -> BridgeResult<WorkspaceList>;
    fn workspaces_delete(&self, id: String) -> BridgeResult<WorkspaceList>;
}

/// Connecting phones and setting them up for capture.
pub trait DevicesSetupBridge: Send + Sync {
    fn devices_inventory(&self) -> BridgeResult<DeviceInventory>;
    /// Watch inventory only while the Connect a Device window is open.
    fn devices_watch(&self, enabled: bool) -> BridgeResult<()>;
    fn devices_list(&self, options: Value) -> BridgeResult<Value>;
    fn devices_connect(&self, input: Value) -> BridgeResult<Value>;
    fn devices_disconnect(&self, input: Value) -> BridgeResult<Value>;
    fn devices_revert_all(&self, input: Value) -> BridgeResult<Value>;
    fn devices_set_options(&self, patch: Value) -> BridgeResult<Value>;
    fn devices_action(&self, action: Value) -> BridgeResult<Value>;
    fn devices_confirm_user_cert(&self, input: Value) -> BridgeResult<Value>;
    fn devices_reopen_cert_installer(&self, input: Value) -> BridgeResult<Value>;
    fn devices_start_adb_pairing(&self, input: Value) -> BridgeResult<Value>;
    fn devices_cancel_adb_pairing(&self, input: Value) -> BridgeResult<Value>;
    fn devices_setup_site(&self, input: Value) -> BridgeResult<Value>;
    fn devices_reboot_simulator(&self, input: Value) -> BridgeResult<Value>;
}

/// Simulators and emulators: actions, logs, files, screen and tools.
pub trait DeviceControlBridge: Send + Sync {
    /// Simulators and devices from every device driver, with what each supports.
    fn device_catalog(&self) -> BridgeResult<DeviceCatalog>;
    fn device_apps(&self, device_id: String) -> BridgeResult<Vec<DeviceApp>>;
    /// Typed device action; the engine validates it against the device before running it.
    fn device_perform(
        &self,
        device_id: String,
        action: DeviceAction,
    ) -> BridgeResult<ActionOutcome>;
    /// Saved screenshots and recordings, newest first; `None` lists every device's.
    fn device_media(
        &self,
        device_id: Option<String>,
        limit: usize,
    ) -> BridgeResult<Vec<DeviceMedia>>;
    /// Device actions taken in Streamglass, newest first; `None` lists every device's.
    fn device_activity(
        &self,
        device_id: Option<String>,
        limit: usize,
    ) -> BridgeResult<Vec<ActivityEntry>>;
    /// Device log lines matching `query`; pass the returned cursor as `after` to follow.
    fn device_logs(&self, device_id: String, query: LogQuery) -> BridgeResult<LogBatch>;
    /// One folder of an app's data.
    fn device_files(
        &self,
        device_id: String,
        bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<Vec<FileEntry>>;
    /// A typed preview of one file in an app's data.
    fn device_read_file(
        &self,
        device_id: String,
        bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<FileContents>;
    /// The views on screen with an accessibility audit.
    fn device_view_tree(&self, device_id: String) -> BridgeResult<ViewTree>;
    /// Capture the screen now; returns a PNG path that the next frames replace.
    /// The screen right now as PNG bytes.
    fn device_frame(&self, device_id: String) -> BridgeResult<Vec<u8>>;
    /// Whether the screen can be touched, or only watched.
    fn device_input_support(&self, device_id: String) -> BridgeResult<InputSupport>;
    /// Touch, drag, type or press a key on the device screen.
    fn device_input(&self, device_id: String, command: InputCommand) -> BridgeResult<()>;
    /// One reading of how hard an app is working on a device.
    fn device_profile(&self, device_id: String, app_id: String) -> BridgeResult<ProfileSample>;
    /// Which helper programs are installed and what installing each missing one would do.
    fn tool_reports(&self) -> BridgeResult<Vec<ToolReport>>;
    /// Install one helper program. Only called after the person presses its button.
    fn install_tool(&self, tool: Tool) -> BridgeResult<InstallOutcome>;
}

/// The MCP agent server.
pub trait AgentBridge: Send + Sync {
    fn mcp_status(&self) -> BridgeResult<McpStatus>;
    fn mcp_set_enabled(&self, enabled: bool) -> BridgeResult<McpStatus>;
    fn mcp_rotate_token(&self) -> BridgeResult<McpStatus>;
    fn mcp_forget_redirect(&self, target: String) -> BridgeResult<McpStatus>;
    /// Client config text for "Copy config" (contains the bearer token).
    fn mcp_copy_config(&self) -> BridgeResult<String>;
}

/// Exporting captures.
pub trait ExportBridge: Send + Sync {
    fn export_record(&self, id: String, kind: ExportKind) -> BridgeResult<ExportPayload>;
    fn export_all(&self) -> BridgeResult<ExportPayload>;
    /// One ZIP for the given captures. With `kind` `None` it holds their cURL, request, response
    /// and (when present) SSE event exports ("Export all"); with a kind, only that format.
    fn export_bundle(
        &self,
        ids: Vec<String>,
        kind: Option<ExportKind>,
    ) -> BridgeResult<ExportPayload>;
    /// cURL command text for Cmd+C / "Export cURL".
    fn curl_command(&self, id: String) -> BridgeResult<String>;
}
