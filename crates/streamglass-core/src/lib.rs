//! Core data models, SQLite WAL storage, LAN guard, security, large-body streaming previews,
//! traffic & user rule engine, search, codecs, custom fields, scenarios, productivity analysis,
//! SSE framing/decoding, timings, and authoritative in-memory engine state for Streamglass.
//!
//! Intentionally independent of GPUI and Tokio runtime assumptions.

pub mod body_store;
pub mod codecs;
pub mod custom_fields;
pub mod export;
pub mod lan_guard;
pub mod large_body;
pub mod models;
pub mod productivity;
pub mod published;
pub mod record_order;
pub mod rules;
pub mod scenarios;
pub mod search;
pub mod security;
pub mod sse;
pub mod state;
pub mod storage;
pub mod timings;
pub mod version;
pub mod zip;

// Key public re-exports for downstream crates (`streamglass-proxy`, `streamglass-api`,
// `streamglass-mcp`, `streamglass-scripts`, `streamglass-platform`, `streamglass-ui`).
pub use body_store::{
    BODIES_SUBDIR, BodySide, EVENTS_SPILL_SUFFIX, SESSIONS_SUBDIR, SpillProbe, bytes_to_utf8_lossy,
    cleanup_orphan_spill_files, collect_record_live_files, copy_spill_for_session,
    decode_body_bytes, ensure_bodies_dir, hydrate_message_from_disk, load_body_from_file,
    load_message_full_body, load_message_raw_body, load_raw_body_from_file,
    load_spilled_event_by_seq, load_spilled_events, load_spilled_events_page,
    message_content_encoding, probe_spill_file, read_body_range_from_file,
    remove_record_spill_files, remove_session_spill_dir, remove_spill_file,
    remove_spill_files_for_id, resolve_spill_path, restrict_file_permissions,
    sanitize_id_component, session_spill_relpath, spill_body_filename, spill_events_filename,
    write_body_file,
};
pub use codecs::{
    CODEC_BODY_LIMIT, CODEC_WARNING, CodecDecodeResult, aes_gcm_decrypt, aes_gcm_encrypt,
    bounded_text, convert_codec, decode_bounded, decode_json_path_field, decode_message, key_bytes,
    prepare_decoded_gate_edit, select_codec, transform,
    validate_profiles as validate_codec_profiles,
};
pub use custom_fields::{
    CustomFieldEngine, CustomFieldResult, DRAIN_SLICE, EVENT_BUDGET, FULL_CACHE_CAP,
    FieldLocationSummary, MAX_EVENTS as CUSTOM_FIELD_MAX_EVENTS, MAX_FULL_TEXT, MAX_TEXT,
    MAX_VALUES, render_value, summarize_value,
};
pub use export::{
    ExportedBundle, ExportedRecord, export_filename, export_record_bundle,
    export_record_bundle_formats, export_record_bundle_formats_with_bodies, export_record_data,
    export_record_data_with_bodies, normalized_endpoint, parse_json_text, parsed_or_raw,
    shell_single_quote,
};
pub use lan_guard::{
    DEV_SERVER_PORTS, DEVICE_REFUSED, DEVICE_TTL_SECONDS, LanClientCheckResult, LanDecisionResult,
    LanGuard, LanPruneResult, REQUEST_TTL_SECONDS, destination_allowed, fnmatch_case,
    is_lan_client_addr, is_restricted_addr, is_this_mac, parse_address, validate_destinations,
    validate_devices,
};
pub use large_body::{
    LARGE_BODY_PREVIEW_LIMIT, LARGE_BODY_WARNING, LargeBodyDecision, MAX_BUFFERED_BODY,
    SPILL_WRITE_FAILED_WARNING_PREFIX, StreamPreviewAccumulator, body_sizes, build_message_value,
    decide_response_buffering, decode_preview, pre_streaming_header_message,
    validate_streamed_header_edit,
};
pub use models::{
    AppAttributionResolver, AppAttributionResult, ApplicationInfo, AppliedRule, AssertionConfig,
    BlockRule, BodyRepresentation, CaptureAnnotation, CaptureNote, CaptureRecord,
    CaptureSessionArchive, CaptureSessionArchiveHeader, CaptureSessionDetail, CaptureSessionMeta,
    CaptureSessionRecordRow, CodecProfile, CoreError, CustomFieldConfig, CustomFieldScriptRequest,
    CustomFieldScriptRunner, DEFAULT_INSPECTED_MIB, DEFAULT_MANAGEMENT_PORT, DEFAULT_PROXY_PORT,
    DecodedGateEdit, DeviceIdentity, ExportAllArchive, FieldLocation, GapStatsSnapshot,
    GateResolution, HeaderOp, HmacApprovalStamp, HttpMessage, JourneyGroup, LanClientApproval,
    LanDestinationPolicy, LanPendingRequest, MAX_BODY, MAX_CAPTURE, MAX_EVENT,
    MAX_INSPECTED_RECORDS, MAX_LIMITED_BYTES, MAX_PINNED_BYTES, MAX_PREVIEW, MAX_RECORDS,
    MAX_RULE_BUNDLE_BYTES, MAX_RULE_BUNDLE_FILES, MAX_RULES, MapLocalRule, MapLocalRuleSummary,
    MapRemoteRule, NetworkConditioner, NetworkProfile, PendingGate, ProductivityConfig,
    RULE_BUNDLE_FORMAT, RULE_BUNDLE_VERSION, RevisionConflict, RewriteRule, Rule, RuleFolder,
    RuleImportSummary, SSL_INTERRUPTION_REASON, SavedFilter, ScenarioConfig, ScenariosSection,
    ScriptExecutionRequest, ScriptExecutionResult, ScriptExecutor, SearchCondition, Settings,
    SettingsUpdate, SseDiagnostics, SseEvent, SseStatus, TimingBreakdown, TlsFailureInfo,
    TrafficRulesConfig, TrafficToolsSummary, WAKE_RESET_REASON, WorkspaceSnapshot,
    build_rule_bundle, is_json_event_data, ordered_rules, validate_annotation, validate_codecs,
    validate_folders, validate_json_path, validate_rules, validate_scenarios, validate_tls_domains,
};
pub use productivity::{
    AssertionResult, ExtractedDocuments, JourneyCluster, JsonPathToken, MAX_ANALYSIS_BYTES,
    MAX_ANALYSIS_EVENTS, MAX_JSONPATH_RESULTS, MAX_JSONPATH_STEPS, RecordAnalysis, RecordFacts,
    apply_saved_filter, classify_content_type, compute_facts, evaluate_assertions,
    extract_documents, group_journeys, parse_json_path, select_json_path, select_tokens,
};
pub use published::{ConfigSnapshot, PublishedConfig};
pub use record_order::{RecordIds, RecordOrder};
pub use rules::{
    FlowRuleContext, RequestStageInput, RequestStageOutcome, RuleGateHandler, RuleRequest,
    RuleResponse, UrlParts, apply_header_ops, apply_message_to_request, apply_message_to_response,
    block_request, check_request_upload_limit, default_port_for_scheme, execute_event_stage,
    execute_request_stage, execute_response_headers_stage, execute_response_stage,
    format_url_parts, map_local_response, map_remote, matches_pattern_method, matching_user_rules,
    needs_request_buffer, network_for, parse_url_parts, process_user_rules, remap_path,
    restore_flow_on_pause, rewrite_request, rewrite_response_body, rewrite_response_headers,
    user_rules_match,
};
pub use scenarios::{
    ScenarioEventDecision, ScenarioHttpError, ValidatedReplayRequest, make_fixture,
    matching_scenario, on_event as scenario_on_event, on_request as scenario_on_request,
    validate_replay_message,
};
pub use search::{
    DEFAULT_SEARCH_CACHE_CAPACITY, MAX_QUERY_CHARS, SEARCH_WARNING, SearchCache, SearchCacheKey,
    SearchMode, SearchResult, SearchScope, combine_condition_matches, evaluate_compound,
    evaluate_record, evaluate_records, record_snapshot, unicode_casefold,
};
pub use security::{
    allow_dev_origin_from_env, body_summary, canonical_python_json, check_management_boundary,
    compute_gate_stamp, event_gate_approval, format_server_name, mcp_approval_key_from_env,
    redirect_gate_approval, response_changes, response_gate_approval, response_security_headers,
    sign_approval_stamp, validate_host, validate_origin, verify_approval_stamp,
    verify_bearer_token,
};
pub use sse::{
    ParsedSseEvent, SSE_DECODE_STEP_LIMIT, SseEventTooLarge, SseParser, SseStreamDecoder,
    serialize_sse_event, serialize_sse_fields,
};
pub use state::{
    AssertionSummaryCounts, EngineState, FolderMutation, LivePendingGate, PreparedRecord,
    RetentionLimits, SettingsSnapshot, SettingsUpdateOutcome, SharedEngineState, SnapshotConfig,
    StateRow,
};
pub use storage::{
    LazyPayload, LoadedCaptures, MAX_ARCHIVE_RECORD_BYTES, MAX_ARCHIVE_WIRE_BYTES,
    MAX_SESSION_BYTES, MAX_SESSIONS, MAX_STORAGE_BYTES, PersistedConfig, RecordWrite, Storage,
    WriteBackpressure, validate_archive_record, validate_session_name,
    write_export_all_v1_json_with_bodies,
};
pub use timings::{
    DEFAULT_GAP_LIMIT, PauseAccumulator, RunningGapStats, TimingInput, compute_timings, gap_stats,
};
pub use version::core_version;
