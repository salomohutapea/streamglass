//! In-process [`UiBackendBridge`] implementation backed directly by [`AppRuntime`].
//!
//! All 80 operations execute directly against `SharedProxyState`, `ProxyRuntime`,
//! `WorkspaceService`, `DeviceService`, `SetupSite`, `UpdateChecker`, and `McpServer`
//! without any loopback HTTP or JSON round-trips on the UI path.

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::path::PathBuf;

use serde_json::{Value, json};
use streamglass_core::lan_guard;
use streamglass_core::storage;
use streamglass_core::{
    BodySide, CaptureAnnotation, CaptureRecord, CaptureSessionMeta, CodecProfile, CoreError,
    FolderMutation, GateResolution, HttpMessage, ProductivityConfig, Rule, RuleFolder,
    RuleImportSummary, ScenarioConfig, SearchMode, SearchScope, SettingsUpdate, SseEvent,
    TrafficRulesConfig,
};
use streamglass_platform::device_control::{
    ActionOutcome, ActivityEntry, DeviceAction, DeviceApp, DeviceCatalog, DeviceMedia,
    FileContents, FileEntry, InputCommand, InputSupport, LogBatch, LogQuery, ProfileSample,
    StoragePath, ViewTree, error_message,
};
use streamglass_platform::device_setup::{
    DeviceConnectRequest, DeviceInventory, DeviceSetupOptionsPatch,
};
use streamglass_platform::devices::DeviceActionInput;
use streamglass_platform::runner::PlatformError;
use streamglass_platform::runner::TokioCommandRunner;
use streamglass_platform::setup_site;
use streamglass_platform::tooling::{InstallOutcome, Tool, ToolKit, ToolReport};
use streamglass_platform::updater::UpdateInfo;
use streamglass_platform::workspaces::{WorkspaceList, WorkspaceSaveInput};
use streamglass_proxy::{ReplayRequestInput, StartRepeatJobRequest};
use streamglass_ui::bridge::prelude::*;
use streamglass_ui::bridge::{
    AboutInfo, ApprovalDecision, ApprovalRequest, BridgeError, BridgeResult, EngineSnapshot,
    ExportKind, ExportPayload, McpStatus, RuleKind, SearchRequest, SearchResponse,
    SettingsSnapshot, UiEventSink,
};

use crate::runtime;
use crate::runtime::AppRuntime;

/// Direct in-process implementation of [`UiBackendBridge`] over [`AppRuntime`].
#[derive(Clone)]
pub struct RealEngineBridge {
    runtime: AppRuntime,
}

impl std::fmt::Debug for RealEngineBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealEngineBridge")
            .field("data_dir", &self.runtime.data_dir())
            .finish()
    }
}

impl RealEngineBridge {
    /// Construct an in-process [`UiBackendBridge`] backed by `runtime`.
    #[must_use]
    pub fn new(runtime: AppRuntime) -> Self {
        Self { runtime }
    }

    /// Borrow the underlying [`AppRuntime`].
    #[must_use]
    pub fn runtime(&self) -> &AppRuntime {
        &self.runtime
    }

    fn decode_with_engine(
        &self,
        url: &str,
        resp_msg: &HttpMessage,
        req_ctx: Option<&HttpMessage>,
        codecs: &[CodecProfile],
        codec_keys: &HashMap<String, String>,
        codec_id: Option<&str>,
    ) -> BridgeResult<Value> {
        let executor = self.runtime.proxy().script_executor();
        let result = streamglass_core::decode_message(
            codecs,
            codec_keys,
            Some(executor.as_ref()),
            url,
            resp_msg,
            codec_id,
            req_ctx,
        )
        .map_err(map_core_err)?;
        serde_json::to_value(result).map_err(|e| BridgeError::Internal(e.to_string()))
    }

    fn snapshot_record(&self, id: &str) -> BridgeResult<(CaptureRecord, bool, PathBuf)> {
        let guard = self.runtime.state().lock();
        let item = guard
            .records
            .get(id)
            .cloned()
            .ok_or_else(|| BridgeError::NotFound("Record not found".into()))?;
        Ok((
            item,
            guard.settings.export_include_metadata,
            guard.bodies_dir().to_path_buf(),
        ))
    }

    fn export_fixture(&self, id: &str) -> BridgeResult<ExportPayload> {
        let guard = self.runtime.state().lock();
        let fixture = guard
            .build_fixture_from_record(id, None, false)
            .map_err(map_core_err)?;
        let json_bytes = serde_json::to_vec_pretty(&fixture)
            .map_err(|e| BridgeError::Internal(e.to_string()))?;
        Ok(ExportPayload {
            suggested_name: format!("{id}-fixture.json"),
            mime: "application/json; charset=utf-8".into(),
            bytes: json_bytes,
        })
    }

    fn export_redacted(&self, id: &str) -> BridgeResult<ExportPayload> {
        let (mut item, _, bodies_dir) = self.snapshot_record(id)?;
        if item.kind == "tunnel" {
            return Err(BridgeError::Validation(
                "SSL inspection is required to export HTTP contents from an encrypted tunnel"
                    .into(),
            ));
        }
        if let Some(req) = item.request.as_mut()
            && req.has_stored_body()
        {
            let _ = streamglass_core::hydrate_message_from_disk(Some(&bodies_dir), req, true);
        }
        if let Some(resp) = item.response.as_mut()
            && resp.has_stored_body()
        {
            let _ = streamglass_core::hydrate_message_from_disk(Some(&bodies_dir), resp, true);
        }
        if let Some(rel) = item.events_file.as_deref().filter(|s| !s.is_empty())
            && let Ok(extra) = streamglass_core::load_spilled_events(&bodies_dir, rel)
        {
            item.events.extend(extra);
        }
        let sanitized = runtime::sanitize_record_export(&item, &[self.runtime.api_token()]);
        let bytes = serde_json::to_vec_pretty(&sanitized)
            .map_err(|e| BridgeError::Internal(e.to_string()))?;
        Ok(ExportPayload {
            suggested_name: format!("{id}-redacted.json"),
            mime: "application/json; charset=utf-8".into(),
            bytes,
        })
    }

    fn export_formatted(&self, id: &str, fmt: &str) -> BridgeResult<ExportPayload> {
        let (item, include_metadata, bodies_dir) = self.snapshot_record(id)?;
        let exported = streamglass_core::export_record_data_with_bodies(
            &item,
            fmt,
            include_metadata,
            Some(&bodies_dir),
        )
        .map_err(map_core_err)?;
        Ok(ExportPayload {
            suggested_name: exported.filename,
            mime: exported.content_type.into(),
            bytes: exported.text.into_bytes(),
        })
    }
}

impl LifecycleBridge for RealEngineBridge {
    fn prepare_quit(&self) -> BridgeResult<streamglass_platform::devices::QuitPrepareResult> {
        let service = self.runtime.device_service().clone();
        self.runtime.block_on(async move {
            // Keep restoration running after the deadline so a timed-out operation is not
            // cancelled midway through changing or journaling system proxy settings.
            let task = tokio::spawn(async move { service.prepare_quit().await });
            match tokio::time::timeout(std::time::Duration::from_secs(12), task).await {
                Ok(Ok(result)) => result.map_err(map_platform_err),
                Ok(Err(error)) => Err(BridgeError::Internal(error.to_string())),
                Err(_) => Err(BridgeError::Internal(
                    "Proxy restoration timed out; saved settings are retained for retry.".into(),
                )),
            }
        })
    }
    fn resume_after_cancelled_quit(&self) -> BridgeResult<()> {
        self.runtime
            .block_on(self.runtime.device_service().restore_monitor(false))
            .map_err(map_platform_err)
    }
    fn data_dir(&self) -> PathBuf {
        self.runtime.data_dir().to_path_buf()
    }
    fn subscribe(&self, sink: UiEventSink) {
        self.runtime.subscribe_ui(sink);
    }
    fn snapshot(&self) -> BridgeResult<EngineSnapshot> {
        Ok(self.runtime.snapshot())
    }
    fn about_info(&self) -> BridgeResult<AboutInfo> {
        Ok(AboutInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
        })
    }
    fn update_status(&self, force: bool) -> BridgeResult<Option<UpdateInfo>> {
        Ok(self.runtime.block_on(self.runtime.check_updates(force)))
    }
}

impl CaptureBridge for RealEngineBridge {
    fn toggle_capture(&self) -> BridgeResult<SettingsSnapshot> {
        let (running, paused) = {
            let guard = self.runtime.state().lock();
            (guard.proxy_running, guard.settings.capture_paused)
        };
        let update = if !running {
            SettingsUpdate {
                proxy_enabled: Some(true),
                capture_paused: Some(false),
                ..Default::default()
            }
        } else {
            SettingsUpdate {
                capture_paused: Some(!paused),
                ..Default::default()
            }
        };
        self.settings_update(update)
    }
    fn toggle_proxy(&self) -> BridgeResult<SettingsSnapshot> {
        let enabled = self.runtime.state().lock().settings.proxy_enabled;
        self.settings_update(SettingsUpdate {
            proxy_enabled: Some(!enabled),
            ..Default::default()
        })
    }
    fn clear_captures(&self, device: Option<String>) -> BridgeResult<usize> {
        let deleted = {
            let mut guard = self.runtime.state().lock();
            match device.as_deref() {
                None => guard.clear_unpinned_captures().map_err(map_core_err)?,
                Some(dev) => {
                    let ids: Vec<String> = guard
                        .record_order
                        .iter()
                        .filter(|id| {
                            guard
                                .records
                                .get(*id)
                                .is_some_and(|r| !r.is_kept() && r.effective_device() == dev)
                        })
                        .cloned()
                        .collect();
                    let mut count = 0usize;
                    for id in ids {
                        count += guard
                            .delete_records(Some(&id), Some(dev))
                            .map_err(map_core_err)?;
                    }
                    count
                }
            }
        };
        self.runtime.emit_state_updated();
        Ok(deleted)
    }
    fn delete_records(&self, ids: Vec<String>) -> BridgeResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let deleted = {
            let mut guard = self.runtime.state().lock();
            let mut count = 0usize;
            for id in &ids {
                count += guard.delete_records(Some(id), None).map_err(map_core_err)?;
            }
            count
        };
        self.runtime.emit_state_updated();
        Ok(deleted)
    }
    fn pin_record(&self, id: String, pinned: bool) -> BridgeResult<()> {
        {
            let mut guard = self.runtime.state().lock();
            guard.set_pin(&id, pinned).map_err(map_core_err)?;
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
    fn set_record_saved(&self, id: String, saved: bool) -> BridgeResult<()> {
        {
            let mut guard = self.runtime.state().lock();
            guard.set_saved(&id, saved).map_err(map_core_err)?;
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
    fn annotate_record(&self, id: String, annotation: CaptureAnnotation) -> BridgeResult<()> {
        {
            let mut guard = self.runtime.state().lock();
            guard
                .annotate_record(&id, annotation)
                .map_err(map_core_err)?;
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
    fn get_record_detail(&self, id: String) -> BridgeResult<Option<CaptureRecord>> {
        let guard = self.runtime.state().lock();
        Ok(guard.records.get(&id).cloned())
    }
    fn load_full_body(&self, id: String, side: BodySide) -> BridgeResult<String> {
        let (msg, bodies_dir) = {
            let guard = self.runtime.state().lock();
            let rec = guard
                .records
                .get(&id)
                .ok_or_else(|| BridgeError::NotFound("Record not found".into()))?;
            let msg = match side {
                BodySide::Request => rec.request.clone(),
                BodySide::Response => rec.response.clone(),
            }
            .ok_or_else(|| BridgeError::NotFound("Body not found".into()))?;
            (msg, guard.bodies_dir().to_path_buf())
        };
        let bytes = streamglass_core::load_message_full_body(Some(&bodies_dir), &msg)
            .map_err(map_core_err)?;
        Ok(streamglass_core::bytes_to_utf8_lossy(&bytes))
    }
    fn load_full_body_raw(&self, id: String, side: BodySide) -> BridgeResult<Vec<u8>> {
        let (msg, bodies_dir) = {
            let guard = self.runtime.state().lock();
            let rec = guard
                .records
                .get(&id)
                .ok_or_else(|| BridgeError::NotFound("Record not found".into()))?;
            let msg = match side {
                BodySide::Request => rec.request.clone(),
                BodySide::Response => rec.response.clone(),
            }
            .ok_or_else(|| BridgeError::NotFound("Body not found".into()))?;
            (msg, guard.bodies_dir().to_path_buf())
        };
        let bytes = streamglass_core::load_message_raw_body(Some(&bodies_dir), &msg)
            .map_err(map_core_err)?;
        Ok(bytes.to_vec())
    }
    fn load_all_events(&self, id: String) -> BridgeResult<Vec<SseEvent>> {
        let (mut events, events_file, bodies_dir) = {
            let guard = self.runtime.state().lock();
            let rec = guard
                .records
                .get(&id)
                .ok_or_else(|| BridgeError::NotFound("Record not found".into()))?;
            (
                rec.events.clone(),
                rec.events_file.clone(),
                guard.bodies_dir().to_path_buf(),
            )
        };
        if let Some(rel) = events_file.as_deref().filter(|s| !s.is_empty()) {
            let extra =
                streamglass_core::load_spilled_events(&bodies_dir, rel).map_err(map_core_err)?;
            events.extend(extra);
        }
        Ok(events)
    }
    fn get_record_analysis(&self, id: String) -> BridgeResult<Value> {
        let mut guard = self.runtime.state().lock();
        let analysis = guard.analyze_record(&id, None).map_err(map_core_err)?;
        serde_json::to_value(analysis).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn search(&self, request: SearchRequest) -> BridgeResult<SearchResponse> {
        let mut guard = self.runtime.state().lock();
        let res = if request.conditions.is_empty()
            && matches!(
                request.scope.as_str(),
                "url" | "request" | "response" | "event"
            ) {
            guard
                .search(&request.scope, &request.query, &request.mode)
                .map_err(map_core_err)?
        } else {
            let scope = SearchScope::parse(&request.scope).map_err(map_core_err)?;
            let mode = SearchMode::parse(&request.mode).map_err(map_core_err)?;
            guard
                .search_with_scope(scope, &request.query, mode, &request.conditions)
                .map_err(map_core_err)?
        };
        Ok(SearchResponse {
            ids: res.ids,
            warning: res.warning,
        })
    }
    fn device_names(&self, addresses: Vec<String>) -> BridgeResult<BTreeMap<String, String>> {
        self.runtime
            .resolve_device_names(&addresses)
            .map_err(BridgeError::Validation)
    }
}

impl SettingsBridge for RealEngineBridge {
    fn settings_update(&self, update: SettingsUpdate) -> BridgeResult<SettingsSnapshot> {
        let outcome = self
            .runtime
            .block_on(self.runtime.proxy().apply_settings_update(update))
            .map_err(map_core_err)?;
        self.runtime.set_proxy_port(outcome.settings.proxy_port);
        self.runtime.emit_state_updated();
        Ok(self.runtime.settings_snapshot())
    }
    fn settings_resolve_lan_device(&self, address: String, allow: bool) -> BridgeResult<()> {
        let now = storage::now_epoch_secs();
        let closed_ids = {
            let mut guard = self.runtime.state().lock();
            let mut settings_next = guard.settings.clone();
            let decision = guard
                .lan_guard
                .decide(&mut settings_next, &address, allow, now)
                .map_err(map_core_err)?;
            guard.settings = settings_next;
            guard.persist_config().map_err(map_core_err)?;
            decision.closed_connection_ids
        };
        if !closed_ids.is_empty() {
            let _rt_guard = self.runtime.enter();
            self.runtime.proxy().close_connection_ids(&closed_ids);
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
    fn settings_forget_lan_device(&self, address: String) -> BridgeResult<()> {
        let normalized = lan_guard::validate_devices(&[address])
            .map_err(map_core_err)?
            .into_iter()
            .next()
            .ok_or_else(|| BridgeError::Validation("Invalid LAN device address".into()))?;
        {
            let mut guard = self.runtime.state().lock();
            guard.settings.lan_devices.retain(|d| d != &normalized);
            guard.settings.lan_device_approvals.remove(&normalized);
            guard.persist_config().map_err(map_core_err)?;
        }
        {
            let _rt_guard = self.runtime.enter();
            self.runtime
                .proxy()
                .close_lan_device_connections(&[normalized]);
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
}

impl RulesBridge for RealEngineBridge {
    fn save_rules(
        &self,
        kind: RuleKind,
        rules: Vec<Rule>,
        expected_revision: u64,
    ) -> BridgeResult<u64> {
        let target_kind = match kind {
            RuleKind::Breakpoints => "breakpoints",
            RuleKind::Scripts => "scripts",
        };
        let new_rev = {
            let mut guard = self.runtime.state().lock();
            let mut combined: Vec<Rule> = guard
                .rules
                .iter()
                .filter(|r| r.kind() != target_kind)
                .cloned()
                .collect();
            combined.extend(rules);
            let (_, rev) = guard
                .put_rules(Some(expected_revision), combined)
                .map_err(map_core_err)?;
            rev
        };
        self.runtime.emit_state_updated();
        Ok(new_rev)
    }
    fn rules_import(&self, bundles: Vec<Value>) -> BridgeResult<RuleImportSummary> {
        let summary = {
            let mut guard = self.runtime.state().lock();
            guard.import_rule_bundles(&bundles).map_err(map_core_err)?
        };
        self.runtime.emit_state_updated();
        Ok(summary)
    }
    fn rules_create_folder(&self, input: FolderMutation) -> BridgeResult<RuleFolder> {
        let folder = {
            let mut guard = self.runtime.state().lock();
            guard.create_folder(input).map_err(map_core_err)?
        };
        self.runtime.emit_state_updated();
        Ok(folder)
    }
    fn rules_update_folder(&self, id: String, input: FolderMutation) -> BridgeResult<RuleFolder> {
        let folder = {
            let mut guard = self.runtime.state().lock();
            guard.update_folder(&id, input).map_err(map_core_err)?
        };
        self.runtime.emit_state_updated();
        Ok(folder)
    }
    fn rules_delete_folder(&self, id: String) -> BridgeResult<()> {
        {
            let mut guard = self.runtime.state().lock();
            guard.delete_folder(&id).map_err(map_core_err)?;
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
}

impl TrafficToolsBridge for RealEngineBridge {
    fn get_traffic_tools(&self) -> BridgeResult<TrafficRulesConfig> {
        let guard = self.runtime.state().lock();
        Ok(guard.traffic_tools.clone())
    }
    fn save_traffic_tools(
        &self,
        config: TrafficRulesConfig,
        expected_revision: u64,
    ) -> BridgeResult<u64> {
        let new_rev = {
            let mut guard = self.runtime.state().lock();
            let (_, rev) = guard
                .put_traffic_tools(Some(expected_revision), config)
                .map_err(map_core_err)?;
            rev
        };
        self.runtime.emit_state_updated();
        Ok(new_rev)
    }
    fn save_scenarios(&self, scenarios: Vec<ScenarioConfig>) -> BridgeResult<()> {
        {
            let mut guard = self.runtime.state().lock();
            guard.put_scenarios(scenarios).map_err(map_core_err)?;
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
    fn get_codecs(&self) -> BridgeResult<Vec<CodecProfile>> {
        let guard = self.runtime.state().lock();
        Ok(guard.codecs.clone())
    }
    fn save_codecs(&self, codecs: Vec<CodecProfile>) -> BridgeResult<()> {
        {
            let mut guard = self.runtime.state().lock();
            guard.put_codecs(codecs).map_err(map_core_err)?;
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
    fn set_codec_key(&self, codec_id: String, key: String) -> BridgeResult<()> {
        {
            let mut guard = self.runtime.state().lock();
            guard.set_codec_key(&codec_id, &key).map_err(map_core_err)?;
        }
        self.runtime.emit_state_updated();
        Ok(())
    }
    fn decode_record(&self, id: &str, codec_id: Option<&str>) -> BridgeResult<Value> {
        let (url, resp_msg, req_ctx, codecs, codec_keys) = {
            let guard = self.runtime.state().lock();
            let rec = guard
                .records
                .get(id)
                .ok_or_else(|| BridgeError::NotFound("Not Found".into()))?;
            let resp = rec
                .response
                .clone()
                .ok_or_else(|| BridgeError::Validation("Response body unavailable".into()))?;
            let url = resp.url.as_deref().unwrap_or(&rec.url).to_string();
            (
                url,
                resp,
                rec.request.clone(),
                guard.codecs.clone(),
                guard.codec_keys.clone(),
            )
        };
        self.decode_with_engine(
            &url,
            &resp_msg,
            req_ctx.as_ref(),
            &codecs,
            &codec_keys,
            codec_id,
        )
    }
    fn decode_pending_gate(&self, token: &str, codec_id: Option<&str>) -> BridgeResult<Value> {
        let (url, resp_msg, req_ctx, codecs, codec_keys) = {
            let guard = self.runtime.state().lock();
            let entry = guard
                .get_pending_gate(token)
                .ok_or_else(|| BridgeError::Conflict("Breakpoint is no longer pending".into()))?;
            if entry.gate.stage != "response" {
                return Err(BridgeError::Validation(
                    "Only response bodies support codecs".into(),
                ));
            }
            let resp: HttpMessage = serde_json::from_value(entry.gate.value.clone())
                .map_err(|_| BridgeError::Validation("Response body unavailable".into()))?;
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
        self.decode_with_engine(
            &url,
            &resp_msg,
            req_ctx.as_ref(),
            &codecs,
            &codec_keys,
            codec_id,
        )
    }
    fn get_productivity(&self) -> BridgeResult<ProductivityConfig> {
        let guard = self.runtime.state().lock();
        Ok(guard.productivity.clone())
    }
    fn save_productivity(
        &self,
        config: ProductivityConfig,
        expected_revision: u64,
    ) -> BridgeResult<u64> {
        let new_rev = {
            let mut guard = self.runtime.state().lock();
            let (rev, _) = guard
                .put_productivity(expected_revision, config)
                .map_err(map_core_err)?;
            rev
        };
        self.runtime.emit_state_updated();
        Ok(new_rev)
    }
}

impl GatesBridge for RealEngineBridge {
    fn resolve_gate(&self, token: String, resolution: GateResolution) -> BridgeResult<()> {
        let _rt_guard = self.runtime.enter();
        self.runtime
            .proxy()
            .resolve_gate(&token, resolution)
            .map_err(map_core_err)
    }
    fn approvals(&self) -> BridgeResult<Vec<ApprovalRequest>> {
        Ok(self.runtime.pending_approvals())
    }
    fn approve_mcp(&self, id: String, decision: ApprovalDecision) -> BridgeResult<()> {
        let allow = matches!(decision, ApprovalDecision::Allow);
        if self.runtime.approval_broker().resolve(&id, allow) {
            Ok(())
        } else {
            Err(BridgeError::NotFound("Approval request not found".into()))
        }
    }
    fn approve_lan(&self, address: String, decision: ApprovalDecision) -> BridgeResult<()> {
        self.settings_resolve_lan_device(address, matches!(decision, ApprovalDecision::Allow))
    }
}

impl ReplayBridge for RealEngineBridge {
    fn replay(&self, request: Value) -> BridgeResult<String> {
        let input: ReplayRequestInput = serde_json::from_value(request)
            .map_err(|e| BridgeError::Validation(format!("Invalid replay request: {e}")))?;
        let _rt_guard = self.runtime.enter();
        self.runtime
            .proxy()
            .replay_request(input)
            .map_err(map_core_err)
    }
    fn repeat_start(&self, config: Value) -> BridgeResult<String> {
        let req: StartRepeatJobRequest = serde_json::from_value(config)
            .map_err(|e| BridgeError::Validation(format!("Invalid repeat request: {e}")))?;
        let _rt_guard = self.runtime.enter();
        let job = self
            .runtime
            .proxy()
            .start_repeat_job(req)
            .map_err(map_core_err)?;
        Ok(job.id)
    }
    fn repeat_cancel(&self, job_id: String) -> BridgeResult<()> {
        self.runtime
            .block_on(self.runtime.proxy().cancel_repeat_job(&job_id))
            .map_err(map_core_err)?;
        Ok(())
    }
    fn repeat_jobs(&self) -> BridgeResult<Value> {
        let jobs = self.runtime.proxy().list_repeat_jobs();
        serde_json::to_value(jobs).map_err(|e| BridgeError::Internal(e.to_string()))
    }
}

impl SessionsBridge for RealEngineBridge {
    fn sessions_list(&self) -> BridgeResult<Vec<CaptureSessionMeta>> {
        let guard = self.runtime.state().lock();
        guard.storage.list_sessions().map_err(map_core_err)
    }
    fn sessions_save(&self, name: String) -> BridgeResult<CaptureSessionMeta> {
        let mut guard = self.runtime.state().lock();
        let records: Vec<CaptureRecord> = guard.records.values().cloned().collect();
        guard
            .storage
            .save_session(&name, &records)
            .map_err(map_core_err)
    }
    fn sessions_get(&self, id: String) -> BridgeResult<Value> {
        let guard = self.runtime.state().lock();
        let detail = guard.storage.load_session(&id).map_err(map_core_err)?;
        serde_json::to_value(detail).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn sessions_delete(&self, id: String) -> BridgeResult<()> {
        let mut guard = self.runtime.state().lock();
        guard.storage.delete_session(&id).map_err(map_core_err)
    }
    fn sessions_import(&self, bytes: Vec<u8>) -> BridgeResult<CaptureSessionMeta> {
        let mut cursor = Cursor::new(&bytes);
        let mut guard = self.runtime.state().lock();
        guard
            .storage
            .import_session_v2_ndjson(&mut cursor)
            .map_err(map_core_err)
    }
    fn sessions_export(&self, id: String) -> BridgeResult<ExportPayload> {
        let db_path = self.runtime.state().lock().storage.db_path().to_owned();
        let mut data = Vec::new();
        let meta = match storage::Storage::open_archive_reader(&db_path).map_err(map_core_err)? {
            Some(reader) => reader.write_session_v2_ndjson(&id, &mut data),
            None => self
                .runtime
                .state()
                .lock()
                .storage
                .write_session_v2_ndjson(&id, &mut data),
        }
        .map_err(map_core_err)?;
        Ok(ExportPayload {
            suggested_name: format!(
                "{}.ndjson",
                runtime::sanitize_export_stem(&meta.name, "session")
            ),
            mime: "application/x-ndjson".into(),
            bytes: data,
        })
    }
}

impl WorkspacesBridge for RealEngineBridge {
    fn workspaces_list(&self) -> BridgeResult<WorkspaceList> {
        Ok(self.runtime.block_on(self.runtime.workspaces().list()))
    }
    fn workspaces_save(&self, id: Option<String>, name: String) -> BridgeResult<WorkspaceList> {
        self.runtime
            .block_on(
                self.runtime
                    .workspaces()
                    .save(WorkspaceSaveInput { id, name }),
            )
            .map_err(map_platform_err)
    }
    fn workspaces_load(&self, id: String) -> BridgeResult<WorkspaceList> {
        self.runtime
            .block_on(self.runtime.workspaces().load(&id))
            .map_err(map_platform_err)
    }
    fn workspaces_rename(&self, id: String, name: String) -> BridgeResult<WorkspaceList> {
        self.runtime
            .block_on(self.runtime.workspaces().rename(&id, &name))
            .map_err(map_platform_err)
    }
    fn workspaces_delete(&self, id: String) -> BridgeResult<WorkspaceList> {
        self.runtime
            .block_on(self.runtime.workspaces().delete(&id))
            .map_err(map_platform_err)
    }
}

impl DevicesSetupBridge for RealEngineBridge {
    fn devices_inventory(&self) -> BridgeResult<DeviceInventory> {
        self.runtime
            .block_on(self.runtime.device_service().setup.inventory())
            .map_err(map_platform_err)
    }
    fn devices_watch(&self, enabled: bool) -> BridgeResult<()> {
        self.runtime
            .block_on(self.runtime.device_service().setup.watch(enabled))
            .map_err(map_platform_err)
    }
    fn devices_list(&self, _options: Value) -> BridgeResult<Value> {
        let res = self
            .runtime
            .block_on(self.runtime.device_service().list())
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_connect(&self, input: Value) -> BridgeResult<Value> {
        let req: DeviceConnectRequest = serde_json::from_value(input)
            .map_err(|e| BridgeError::Validation(format!("Invalid device request: {e}")))?;
        let res = self
            .runtime
            .block_on(self.runtime.device_service().setup.connect(req))
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_disconnect(&self, input: Value) -> BridgeResult<Value> {
        let req: DeviceConnectRequest = serde_json::from_value(input)
            .map_err(|e| BridgeError::Validation(format!("Invalid device request: {e}")))?;
        let res = self
            .runtime
            .block_on(self.runtime.device_service().setup.disconnect(req))
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_revert_all(&self, _input: Value) -> BridgeResult<Value> {
        let res = self
            .runtime
            .block_on(self.runtime.device_service().setup.revert_all())
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_set_options(&self, patch: Value) -> BridgeResult<Value> {
        let parsed: DeviceSetupOptionsPatch = serde_json::from_value(patch)
            .map_err(|e| BridgeError::Validation(format!("Invalid device options patch: {e}")))?;
        let res = self
            .runtime
            .block_on(self.runtime.device_service().setup.set_options(parsed))
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_action(&self, action: Value) -> BridgeResult<Value> {
        let obj = action
            .as_object()
            .ok_or_else(|| BridgeError::Validation("Expected device action object".into()))?;
        let action_name = obj
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| BridgeError::Validation("Expected action string".into()))?
            .to_string();
        let input = DeviceActionInput {
            action: action_name,
            target: obj
                .get("target")
                .and_then(Value::as_str)
                .map(str::to_string),
            network_target: obj
                .get("networkTarget")
                .and_then(Value::as_str)
                .map(str::to_string),
            metro: obj.get("metro").and_then(Value::as_bool),
            only_owned: obj
                .get("onlyOwned")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        let res = self
            .runtime
            .block_on(self.runtime.device_service().perform(input))
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_confirm_user_cert(&self, input: Value) -> BridgeResult<Value> {
        let req: DeviceConnectRequest = serde_json::from_value(input)
            .map_err(|e| BridgeError::Validation(format!("Invalid device request: {e}")))?;
        let res = self
            .runtime
            .block_on(self.runtime.device_service().setup.confirm(req))
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_reopen_cert_installer(&self, input: Value) -> BridgeResult<Value> {
        let req: DeviceConnectRequest = serde_json::from_value(input)
            .map_err(|e| BridgeError::Validation(format!("Invalid device request: {e}")))?;
        self.runtime
            .block_on(self.runtime.device_service().setup.reopen(req))
            .map_err(map_platform_err)?;
        Ok(json!({ "ok": true }))
    }
    fn devices_start_adb_pairing(&self, _input: Value) -> BridgeResult<Value> {
        let res = self
            .runtime
            .block_on(self.runtime.device_service().setup.start_pairing())
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_cancel_adb_pairing(&self, _input: Value) -> BridgeResult<Value> {
        self.runtime.device_service().setup.cancel_pairing();
        Ok(json!({ "ok": true }))
    }
    fn devices_setup_site(&self, input: Value) -> BridgeResult<Value> {
        let (proxy_port, lan_on) = {
            let st = self.runtime.state().lock();
            (
                runtime::effective_proxy_port(st.settings.proxy_port),
                runtime::setup_site_allowed(&st.settings),
            )
        };
        // The setup page listens on every interface, so it runs only while LAN access is on.
        let enabled = lan_on
            && input
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
        let port = input
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or_else(|| setup_site::default_setup_port(proxy_port));
        self.runtime
            .block_on(self.runtime.setup_site().sync(enabled, port));
        let status = self.runtime.setup_site().status();
        serde_json::to_value(status).map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn devices_reboot_simulator(&self, input: Value) -> BridgeResult<Value> {
        let req: DeviceConnectRequest = serde_json::from_value(input)
            .map_err(|e| BridgeError::Validation(format!("Invalid device request: {e}")))?;
        let res = self
            .runtime
            .block_on(self.runtime.device_service().setup.reboot_simulator(req))
            .map_err(map_platform_err)?;
        serde_json::to_value(res).map_err(|e| BridgeError::Internal(e.to_string()))
    }
}

impl DeviceControlBridge for RealEngineBridge {
    fn device_catalog(&self) -> BridgeResult<DeviceCatalog> {
        Ok(self.runtime.block_on(self.runtime.device_hub().catalog()))
    }
    fn device_apps(&self, device_id: String) -> BridgeResult<Vec<DeviceApp>> {
        self.runtime
            .block_on(self.runtime.device_hub().apps(&device_id))
            .map_err(map_device_err)
    }
    fn device_perform(
        &self,
        device_id: String,
        action: DeviceAction,
    ) -> BridgeResult<ActionOutcome> {
        self.runtime
            .block_on(self.runtime.device_hub().perform(&device_id, &action))
            .map_err(map_device_err)
    }
    fn device_media(
        &self,
        device_id: Option<String>,
        limit: usize,
    ) -> BridgeResult<Vec<DeviceMedia>> {
        self.runtime
            .device_hub()
            .media(device_id.as_deref(), limit)
            .map_err(map_device_err)
    }
    fn device_activity(
        &self,
        device_id: Option<String>,
        limit: usize,
    ) -> BridgeResult<Vec<ActivityEntry>> {
        self.runtime
            .device_hub()
            .activity(device_id.as_deref(), limit)
            .map_err(map_device_err)
    }
    fn device_logs(&self, device_id: String, query: LogQuery) -> BridgeResult<LogBatch> {
        self.runtime
            .block_on(self.runtime.device_hub().logs(&device_id, &query))
            .map_err(map_device_err)
    }
    fn device_files(
        &self,
        device_id: String,
        bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<Vec<FileEntry>> {
        self.runtime
            .block_on(
                self.runtime
                    .device_hub()
                    .list_files(&device_id, &bundle_id, &path),
            )
            .map_err(map_device_err)
    }
    fn device_read_file(
        &self,
        device_id: String,
        bundle_id: String,
        path: StoragePath,
    ) -> BridgeResult<FileContents> {
        self.runtime
            .block_on(
                self.runtime
                    .device_hub()
                    .read_file(&device_id, &bundle_id, &path),
            )
            .map_err(map_device_err)
    }
    fn device_view_tree(&self, device_id: String) -> BridgeResult<ViewTree> {
        self.runtime
            .block_on(self.runtime.device_hub().view_tree(&device_id))
            .map_err(map_device_err)
    }
    fn device_frame(&self, device_id: String) -> BridgeResult<Vec<u8>> {
        self.runtime
            .block_on(self.runtime.device_hub().mirror_frame(&device_id))
            .map_err(map_device_err)
    }
    fn device_input_support(&self, device_id: String) -> BridgeResult<InputSupport> {
        self.runtime
            .block_on(self.runtime.device_hub().input_support(&device_id))
            .map_err(map_device_err)
    }
    fn device_input(&self, device_id: String, command: InputCommand) -> BridgeResult<()> {
        self.runtime
            .block_on(self.runtime.device_hub().send_input(&device_id, command))
            .map_err(map_device_err)
    }
    fn device_profile(&self, device_id: String, app_id: String) -> BridgeResult<ProfileSample> {
        self.runtime
            .block_on(self.runtime.device_hub().profile(&device_id, &app_id))
            .map_err(map_device_err)
    }
    fn tool_reports(&self) -> BridgeResult<Vec<ToolReport>> {
        Ok(self.runtime.block_on(tool_kit().reports()))
    }
    fn install_tool(&self, tool: Tool) -> BridgeResult<InstallOutcome> {
        self.runtime
            .block_on(tool_kit().install(tool))
            .map_err(BridgeError::Internal)
    }
}

impl AgentBridge for RealEngineBridge {
    fn mcp_status(&self) -> BridgeResult<McpStatus> {
        Ok(self.runtime.mcp_status())
    }
    fn mcp_set_enabled(&self, enabled: bool) -> BridgeResult<McpStatus> {
        self.runtime
            .block_on(self.runtime.set_mcp_enabled(enabled))
            .map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn mcp_rotate_token(&self) -> BridgeResult<McpStatus> {
        self.runtime
            .block_on(self.runtime.rotate_mcp_token())
            .map_err(|e| BridgeError::Internal(e.to_string()))
    }
    fn mcp_forget_redirect(&self, target: String) -> BridgeResult<McpStatus> {
        self.runtime
            .block_on(self.runtime.forget_mcp_redirect(&target))
            .map_err(|e| BridgeError::Validation(e.to_string()))
    }
    fn mcp_copy_config(&self) -> BridgeResult<String> {
        Ok(self.runtime.mcp_copy_config())
    }
}

impl ExportBridge for RealEngineBridge {
    fn export_record(&self, id: String, kind: ExportKind) -> BridgeResult<ExportPayload> {
        match kind {
            ExportKind::Fixture => self.export_fixture(&id),
            ExportKind::Redacted => self.export_redacted(&id),
            ExportKind::Curl => self.export_formatted(&id, "curl"),
            ExportKind::Request => self.export_formatted(&id, "request"),
            ExportKind::Response => self.export_formatted(&id, "response"),
            ExportKind::SseEvents => self.export_formatted(&id, "events"),
        }
    }
    fn export_all(&self) -> BridgeResult<ExportPayload> {
        // Snapshot under the lock, then serialize without it so exporting never stalls the proxy.
        let (snapshot, bodies_dir): (Vec<CaptureRecord>, PathBuf) = {
            let guard = self.runtime.state().lock();
            (
                guard.records.values().cloned().collect(),
                guard.bodies_dir().to_path_buf(),
            )
        };
        let records: Vec<&CaptureRecord> = snapshot.iter().collect();
        let mut buf = Vec::new();
        storage::write_export_all_v1_json_with_bodies(&records, Some(&bodies_dir), &mut buf)
            .map_err(map_core_err)?;
        Ok(ExportPayload {
            suggested_name: "streamglass-session.json".into(),
            mime: "application/json; charset=utf-8".into(),
            bytes: buf,
        })
    }
    fn export_bundle(
        &self,
        ids: Vec<String>,
        kind: Option<ExportKind>,
    ) -> BridgeResult<ExportPayload> {
        let only =
            match kind {
                Some(kind) => Some(kind.bundle_format().ok_or_else(|| {
                    BridgeError::Validation("This format can't be bundled".into())
                })?),
                None => None,
            };
        // Clone under the lock, then format and compress without it.
        let (records, include_metadata, bodies_dir) = {
            let guard = self.runtime.state().lock();
            let records: Vec<CaptureRecord> = ids
                .iter()
                .filter_map(|id| guard.records.get(id).cloned())
                .collect();
            (
                records,
                guard.settings.export_include_metadata,
                guard.bodies_dir().to_path_buf(),
            )
        };
        if records.is_empty() {
            return Err(BridgeError::NotFound("Record not found".into()));
        }
        let bundle = streamglass_core::export_record_bundle_formats_with_bodies(
            &records,
            only,
            include_metadata,
            Some(&bodies_dir),
        )
        .map_err(map_core_err)?;
        Ok(ExportPayload {
            suggested_name: bundle.filename,
            mime: "application/zip".into(),
            bytes: bundle.bytes,
        })
    }
    fn curl_command(&self, id: String) -> BridgeResult<String> {
        let (item, _, bodies_dir) = self.snapshot_record(&id)?;
        streamglass_core::export_record_data_with_bodies(&item, "curl", false, Some(&bodies_dir))
            .map(|exported| exported.text)
            .map_err(map_core_err)
    }
}

fn map_core_err(err: CoreError) -> BridgeError {
    match err {
        CoreError::Validation(m) => BridgeError::Validation(m),
        CoreError::Json(e) => BridgeError::Validation(e.to_string()),
        CoreError::NotFound(m) => BridgeError::NotFound(m),
        CoreError::RevisionRequired(m) => BridgeError::Validation(m),
        CoreError::RevisionConflict(rc) => BridgeError::Conflict(rc.message),
        CoreError::Conflict { message, .. } => BridgeError::Conflict(message),
        CoreError::Forbidden { message, .. } | CoreError::Unauthorized(message) => {
            BridgeError::Denied(message)
        }
        CoreError::Storage(e) => BridgeError::Io(e.to_string()),
        CoreError::Io(e) => BridgeError::Io(e.to_string()),
        CoreError::Internal(m) => BridgeError::Internal(m),
    }
}

fn map_device_err(err: PlatformError) -> BridgeError {
    let message = error_message(&err);
    match err {
        PlatformError::InvalidInput(_) => BridgeError::Validation(message),
        PlatformError::Unsupported(_) => BridgeError::Conflict(message),
        PlatformError::Io(_) => BridgeError::Io(message),
        PlatformError::StorageLimit(_) => BridgeError::Validation(message),
        _ => BridgeError::Internal(message),
    }
}

fn map_platform_err(err: PlatformError) -> BridgeError {
    match err {
        PlatformError::InvalidInput(m) | PlatformError::StorageLimit(m) => {
            BridgeError::Validation(m)
        }
        PlatformError::ProxyPermission(m) => BridgeError::Denied(m),
        PlatformError::Io(e) => BridgeError::Io(e.to_string()),
        other => BridgeError::Internal(other.to_string()),
    }
}

fn tool_kit() -> ToolKit {
    ToolKit::new(std::sync::Arc::new(TokioCommandRunner))
}
